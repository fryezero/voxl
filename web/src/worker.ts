// Owns the WebSocket + optional WebTransport (HTTP/3 QUIC) connection, decodes H.264 /
// HEVC / H.264 4:4:4 with WebCodecs (`prefer-hardware` for Intel Quick Sync / Apple /
// NVIDIA / AMD), and presents decoded VideoFrames via WebGPU `importExternalTexture`
// (zero-copy + CAS text sharpening), falling back to WebGL2 and then 2D OffscreenCanvas.
import {
	Bin,
	cmd,
	parseVideoHeader,
	VIDEO_HEADER_BYTES,
	WireCodec,
} from './protocol';
import type {
	FromWorker,
	PcmChunk,
	ServerMessage,
	Stats,
	Stripe,
	StripeFrame,
	SupportedCodecs,
	ToWorker,
	WebTransportConfig,
} from './protocol';

declare const self: DedicatedWorkerGlobalScope;

const searchParams = new URLSearchParams(self.location.search);
const noDraw = /nodraw/.test(self.location.search);
// Default to WebGL2 (shares ANGLE D3D11 directly with Windows D3D11VideoDecoder,
// avoiding Intel's disable_sharing_nv12_from_d3d11_to_d3d12 D3D12 WebGPU bug).
// Opt in to WebGPU with ?renderer=webgpu.
const useWebGPU = searchParams.get('renderer') === 'webgpu';
let presentToMain = false;
let ws: WebSocket | null = null;
let url = '';
let canvas: OffscreenCanvas | null = null;
let gpuRenderer: GPURenderer | null = null;
let glRenderer: GLRenderer | null = null;
let ctx2d: OffscreenCanvasRenderingContext2D | null = null;
let sharpenAmount = 0;
let audioDecoder: AudioDecoder | null = null;
let audioPort: MessagePort | null = null;
let audioTs = 0;
let wantVideo = true;
let wantAudio = false;
let supportedCodecs: SupportedCodecs = {
	h264: true,
	h264Hw: false,
	hevc: false,
	hevcHw: false,
	h264_444: false,
};

// Optional WebTransport (QUIC) media upgrade state.
interface WtSession {
	transport: any;
	ctrlWriter: WritableStreamDefaultWriter<Uint8Array>;
	closed: boolean;
}
let wt: WtSession | null = null;
let wtAttempted = false;

// ---- WebGPU zero-copy renderer (`importExternalTexture` + 5-tap CAS sharpening) ----

const WGSL_SRC = `
struct Params {
	texel: vec2<f32>,
	sharp: f32,
	_pad: f32,
};

@group(0) @binding(0) var samp: sampler;
@group(0) @binding(1) var extTex: texture_external;
@group(0) @binding(2) var<uniform> params: Params;

struct VsOut {
	@builtin(position) pos: vec4<f32>,
	@location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vid: u32) -> VsOut {
	var quad = array<vec2<f32>, 4>(
		vec2<f32>(0.0, 0.0),
		vec2<f32>(1.0, 0.0),
		vec2<f32>(0.0, 1.0),
		vec2<f32>(1.0, 1.0)
	);
	let q = quad[vid];
	var out: VsOut;
	out.uv = q;
	out.pos = vec4<f32>(q.x * 2.0 - 1.0, 1.0 - q.y * 2.0, 0.0, 1.0);
	return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
	let c = textureSampleBaseClampToEdge(extTex, samp, in.uv).rgb;
	if (params.sharp <= 0.001) {
		return vec4<f32>(c, 1.0);
	}
	let n = textureSampleBaseClampToEdge(extTex, samp, in.uv + vec2<f32>(0.0, -params.texel.y)).rgb;
	let s = textureSampleBaseClampToEdge(extTex, samp, in.uv + vec2<f32>(0.0,  params.texel.y)).rgb;
	let e = textureSampleBaseClampToEdge(extTex, samp, in.uv + vec2<f32>( params.texel.x, 0.0)).rgb;
	let w = textureSampleBaseClampToEdge(extTex, samp, in.uv + vec2<f32>(-params.texel.x, 0.0)).rgb;
	let mn = min(c, min(min(n, s), min(e, w)));
	let mx = max(c, max(max(n, s), max(e, w)));
	let amp = sqrt(clamp(min(mn, vec3<f32>(1.0) - mx) / max(mx, vec3<f32>(1e-5)), vec3<f32>(0.0), vec3<f32>(1.0)));
	let peak = -1.0 / mix(8.0, 5.0, params.sharp);
	let weight = amp * peak;
	let num = (n + s + e + w) * weight + c;
	let den = 4.0 * weight + vec3<f32>(1.0);
	return vec4<f32>(clamp(num / den, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
`;

class GPURenderer {
	device: any;
	ctx: any;
	pipeline: any;
	sampler: any;
	uniformBuf: any;
	format: string;
	uniformData = new Float32Array(4);

	constructor(device: any, ctx: any, format: string) {
		this.device = device;
		this.ctx = ctx;
		this.format = format;
		this.configure();

		const module = device.createShaderModule({ code: WGSL_SRC });
		this.pipeline = device.createRenderPipeline({
			layout: 'auto',
			vertex: { module, entryPoint: 'vs' },
			fragment: {
				module,
				entryPoint: 'fs',
				targets: [{ format }],
			},
			primitive: { topology: 'triangle-strip' },
		});
		this.sampler = device.createSampler({
			magFilter: 'linear',
			minFilter: 'linear',
		});
		this.uniformBuf = device.createBuffer({
			size: 16,
			usage: 0x0040 | 0x0008, // UNIFORM | COPY_DST
		});
	}

	configure() {
		this.ctx.configure({
			device: this.device,
			format: this.format,
			alphaMode: 'opaque',
		});
	}

	draw(frame: VideoFrame, sharp: number) {
		const fw = frame.displayWidth || 1;
		const fh = frame.displayHeight || 1;
		this.uniformData[0] = 1 / fw;
		this.uniformData[1] = 1 / fh;
		this.uniformData[2] = sharp;
		this.uniformData[3] = 0;
		this.device.queue.writeBuffer(this.uniformBuf, 0, this.uniformData);

		const extTex = this.device.importExternalTexture({ source: frame });
		const bindGroup = this.device.createBindGroup({
			layout: this.pipeline.getBindGroupLayout(0),
			entries: [
				{ binding: 0, resource: this.sampler },
				{ binding: 1, resource: extTex },
				{ binding: 2, resource: { buffer: this.uniformBuf } },
			],
		});

		const encoder = this.device.createCommandEncoder();
		const pass = encoder.beginRenderPass({
			colorAttachments: [
				{
					view: this.ctx.getCurrentTexture().createView(),
					loadOp: 'clear',
					storeOp: 'store',
					clearValue: { r: 0, g: 0, b: 0, a: 1 },
				},
			],
		});
		pass.setPipeline(this.pipeline);
		pass.setBindGroup(0, bindGroup);
		pass.draw(4);
		pass.end();
		this.device.queue.submit([encoder.finish()]);
	}
}

// ---- WebGL2 renderer with Contrast Adaptive Sharpening (CAS) ----

const VS_SRC = `#version 300 es
precision highp float;
uniform vec4 uRect; // (x, y, w, h) in normalized [0..1] top-down screen coordinates
out vec2 vUv;
void main() {
	vec2 quad[4] = vec2[4](vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(1.0, 1.0));
	vec2 q = quad[gl_VertexID];
	vUv = q;
	vec2 dst = uRect.xy + q * uRect.zw;
	gl_Position = vec4(dst.x * 2.0 - 1.0, 1.0 - dst.y * 2.0, 0.0, 1.0);
}
`;

const FS_SRC = `#version 300 es
precision highp float;
uniform sampler2D uTex;
uniform vec2 uTexel;
uniform float uSharp;
in vec2 vUv;
out vec4 outColor;
void main() {
	vec3 c = texture(uTex, vUv).rgb;
	if (uSharp <= 0.001) {
		outColor = vec4(c, 1.0);
		return;
	}
	vec3 n = texture(uTex, vUv + vec2(0.0, -uTexel.y)).rgb;
	vec3 s = texture(uTex, vUv + vec2(0.0,  uTexel.y)).rgb;
	vec3 e = texture(uTex, vUv + vec2( uTexel.x, 0.0)).rgb;
	vec3 w = texture(uTex, vUv + vec2(-uTexel.x, 0.0)).rgb;
	vec3 mn = min(c, min(min(n, s), min(e, w)));
	vec3 mx = max(c, max(max(n, s), max(e, w)));
	vec3 amp = clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-5)), 0.0, 1.0);
	amp = sqrt(amp);
	float peak = -1.0 / mix(8.0, 5.0, uSharp);
	vec3 weight = amp * peak;
	vec3 num = (n + s + e + w) * weight + c;
	vec3 den = 4.0 * weight + 1.0;
	outColor = vec4(clamp(num / den, 0.0, 1.0), 1.0);
}
`;

class GLRenderer {
	gl: WebGL2RenderingContext;
	prog: WebGLProgram;
	tex: WebGLTexture;
	uRect: WebGLUniformLocation | null;
	uTexel: WebGLUniformLocation | null;
	uSharp: WebGLUniformLocation | null;
	vao: WebGLVertexArrayObject | null;

	constructor(gl: WebGL2RenderingContext) {
		this.gl = gl;
		const compile = (type: number, src: string) => {
			const s = gl.createShader(type)!;
			gl.shaderSource(s, src);
			gl.compileShader(s);
			if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
				const err = gl.getShaderInfoLog(s);
				gl.deleteShader(s);
				throw new Error('shader compile failed: ' + err);
			}
			return s;
		};
		const vs = compile(gl.VERTEX_SHADER, VS_SRC);
		const fs = compile(gl.FRAGMENT_SHADER, FS_SRC);
		const prog = gl.createProgram()!;
		gl.attachShader(prog, vs);
		gl.attachShader(prog, fs);
		gl.linkProgram(prog);
		gl.deleteShader(vs);
		gl.deleteShader(fs);
		if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
			throw new Error('program link failed: ' + gl.getProgramInfoLog(prog));
		}
		this.prog = prog;
		this.uRect = gl.getUniformLocation(prog, 'uRect');
		this.uTexel = gl.getUniformLocation(prog, 'uTexel');
		this.uSharp = gl.getUniformLocation(prog, 'uSharp');
		this.vao = gl.createVertexArray();

		const tex = gl.createTexture()!;
		gl.bindTexture(gl.TEXTURE_2D, tex);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
		this.tex = tex;
	}

	draw(frame: VideoFrame, y: number, totalW: number, totalH: number, sharp: number) {
		const gl = this.gl;
		gl.viewport(0, 0, totalW, totalH);
		gl.useProgram(this.prog);
		gl.bindVertexArray(this.vao);
		gl.activeTexture(gl.TEXTURE0);
		gl.bindTexture(gl.TEXTURE_2D, this.tex);
		gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, frame);
		const fw = frame.displayWidth || totalW;
		const fh = frame.displayHeight || totalH;
		gl.uniform4f(this.uRect, 0, y / totalH, 1, fh / totalH);
		gl.uniform2f(this.uTexel, 1 / Math.max(1, fw), 1 / Math.max(1, fh));
		gl.uniform1f(this.uSharp, sharp);
		gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
	}
}

async function initRenderer(c: OffscreenCanvas) {
	if (presentToMain || gpuRenderer || glRenderer || ctx2d) return;

	// Optional WebGPU (`?renderer=webgpu`): uses `importExternalTexture`.
	const navGpu = (navigator as any).gpu;
	if (useWebGPU && navGpu) {
		try {
			const adapter = await navGpu.requestAdapter({
				powerPreference: 'low-power',
			});
			if (adapter) {
				const device = await adapter.requestDevice();
				if (typeof device.importExternalTexture === 'function') {
					const ctx = c.getContext('webgpu' as any);
					if (ctx) {
						const format = navGpu.getPreferredCanvasFormat();
						gpuRenderer = new GPURenderer(device, ctx, format);
						return;
					}
				}
			}
		} catch (e) {
			post({ t: 'log', s: 'WebGPU unavailable, falling back to WebGL2: ' + e });
		}
	}

	try {
		const gl = c.getContext('webgl2', {
			alpha: false,
			antialias: false,
			depth: false,
			stencil: false,
			desynchronized: true,
			preserveDrawingBuffer: true,
			powerPreference: 'low-power',
		});
		if (gl) {
			glRenderer = new GLRenderer(gl);
			return;
		}
	} catch (e) {
		post({ t: 'log', s: 'WebGL2 unavailable, falling back to 2D canvas: ' + e });
	}
	try {
		ctx2d = c.getContext('2d', { alpha: false, desynchronized: true });
	} catch {
		try {
			ctx2d = c.getContext('2d');
		} catch {
			ctx2d = null;
		}
	}
}

// ---- Decoder & frame queue ----

interface StripeState {
	dec: VideoDecoder | null;
	codec: string | null;
	hwDecode: boolean;
	waitingKey: boolean;
	ts: number;
	ids: Map<number, number>;
}
interface PendingFrame {
	need: number;
	got: StripeFrame[];
	t0: number;
}
let layout: Stripe[] = [];
const stripes: StripeState[] = [];
const frames = new Map<number, PendingFrame>();
const order: number[] = [];
let kfRequested = 0;
const st = {
	frames: 0,
	bytes: 0,
	decodeMs: 0,
	pipeMs: 0,
	lastReport: performance.now(),
	dropped: 0,
};

const encoderUtf8 = new TextEncoder();
const decoderUtf8 = new TextDecoder();

function sendControl(s: string) {
	if (wt && !wt.closed) {
		const payload = encoderUtf8.encode(s);
		const framed = new Uint8Array(5 + payload.byteLength);
		framed[0] = 0x00;
		const dv = new DataView(framed.buffer);
		dv.setUint32(1, payload.byteLength, false);
		framed.set(payload, 5);
		wt.ctrlWriter.write(framed).catch(() => closeWebTransport());
		return;
	}
	if (ws && ws.readyState === WebSocket.OPEN) ws.send(s);
}

function sendBinary(buf: ArrayBuffer) {
	if (wt && !wt.closed) {
		const payload = new Uint8Array(buf);
		const framed = new Uint8Array(5 + payload.byteLength);
		framed[0] = 0x01;
		const dv = new DataView(framed.buffer);
		dv.setUint32(1, payload.byteLength, false);
		framed.set(payload, 5);
		wt.ctrlWriter.write(framed).catch(() => closeWebTransport());
		return;
	}
	if (ws && ws.readyState === WebSocket.OPEN) ws.send(buf);
}

function post(m: FromWorker, transfer: Transferable[] = []) {
	self.postMessage(m, transfer);
}

// ---- WebTransport (HTTP/3 QUIC) auto-upgrade ----

function base64ToBytes(b64: string): Uint8Array {
	const bin = atob(b64);
	const out = new Uint8Array(bin.length);
	for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
	return out;
}

function closeWebTransport() {
	if (!wt) return;
	const cur = wt;
	wt = null;
	cur.closed = true;
	try {
		cur.ctrlWriter.close().catch(() => {});
	} catch {}
	try {
		cur.transport.close();
	} catch {}
	if (ws && ws.readyState === WebSocket.OPEN && wantVideo) {
		resetDecoder();
		ws.send(cmd.video(true));
		ws.send(cmd.audio(wantAudio));
	}
}

async function tryWebTransport(cfg: WebTransportConfig) {
	if (wtAttempted || wt || typeof (self as any).WebTransport === 'undefined') return;
	wtAttempted = true;
	try {
		const base = new URL(url);
		const wtUrl = new URL(`https://${base.hostname}:${cfg.port}/wt`);
		wtUrl.search = base.search;
		const hash = base64ToBytes(cfg.certHash);
		const WT = (self as any).WebTransport;
		const transport = new WT(wtUrl.href, {
			serverCertificateHashes: [{ algorithm: 'sha-256', value: hash.buffer }],
		});
		const timeout = new Promise((_, rej) =>
			setTimeout(() => rej(new Error('timeout')), 2500)
		);
		await Promise.race([transport.ready, timeout]);
		const bi = await transport.createBidirectionalStream();
		const ctrlWriter = bi.writable.getWriter();
		const sess: WtSession = { transport, ctrlWriter, closed: false };
		wt = sess;

		if (ws && ws.readyState === WebSocket.OPEN) {
			ws.send(cmd.video(false));
			ws.send(cmd.audio(false));
		}
		resetDecoder();
		sendControl(
			cmd.caps(
				supportedCodecs.h264,
				supportedCodecs.hevcHw || supportedCodecs.hevc,
				supportedCodecs.h264_444
			)
		);
		sendControl(cmd.video(wantVideo));
		sendControl(cmd.audio(wantAudio));

		(async () => {
			const reader = bi.readable.getReader();
			let acc = new Uint8Array(0);
			const concat = (a: Uint8Array, b: Uint8Array) => {
				const r = new Uint8Array(a.length + b.length);
				r.set(a, 0);
				r.set(b, a.length);
				return r;
			};
			try {
				while (true) {
					const { value, done } = await reader.read();
					if (done) break;
					acc = concat(acc, value);
					while (acc.length >= 5) {
						const kind = acc[0];
						const len = new DataView(acc.buffer, acc.byteOffset + 1, 4).getUint32(0, false);
						if (acc.length < 5 + len) break;
						const payload = acc.subarray(5, 5 + len);
						acc = acc.subarray(5 + len);
						if (kind === 0x00) onText(decoderUtf8.decode(payload));
					}
				}
			} catch {}
			closeWebTransport();
		})();

		(async () => {
			const reader = transport.incomingUnidirectionalStreams.getReader();
			try {
				while (true) {
					const { value: stream, done } = await reader.read();
					if (done) break;
					(async () => {
						const sr = stream.getReader();
						const chunks: Uint8Array[] = [];
						let total = 0;
						try {
							while (true) {
								const { value, done: sd } = await sr.read();
								if (sd) break;
								chunks.push(value);
								total += value.byteLength;
							}
						} catch {
							return;
						}
						if (total === 0) return;
						const merged = new Uint8Array(total);
						let off = 0;
						for (const c of chunks) {
							merged.set(c, off);
							off += c.byteLength;
						}
						onBin(merged);
					})();
				}
			} catch {}
		})();

		if (transport.datagrams?.readable) {
			(async () => {
				const dr = transport.datagrams.readable.getReader();
				try {
					while (true) {
						const { value, done } = await dr.read();
						if (done) break;
						onBin(value instanceof Uint8Array ? value : new Uint8Array(value));
					}
				} catch {}
			})();
		}

		transport.closed.then(() => closeWebTransport()).catch(() => closeWebTransport());
	} catch {
		// Expected behind TCP-only proxies like Cloudflare Tunnel.
	}
}

// ---- WebSocket connection ----

function onBin(b: Uint8Array) {
	switch (b[0]) {
		case Bin.Video:
			onVideo(b);
			break;
		case Bin.Audio:
			onAudio(b);
			break;
		case Bin.Cursor: {
			const copy = b.slice().buffer;
			post({ t: 'cursor', buf: copy }, [copy]);
			break;
		}
		case Bin.ClipImage: {
			const copy = b.slice().buffer;
			post({ t: 'clipImage', buf: copy }, [copy]);
			break;
		}
	}
}

function connect() {
	wtAttempted = false;
	const sock = new WebSocket(url);
	ws = sock;
	sock.binaryType = 'arraybuffer';
	sock.addEventListener('open', () => {
		post({ t: 'status', s: 'open' });
		sendControl(
			cmd.caps(
				supportedCodecs.h264,
				supportedCodecs.hevcHw || supportedCodecs.hevc,
				supportedCodecs.h264_444
			)
		);
		sendControl(cmd.video(wantVideo));
		sendControl(cmd.audio(wantAudio));
	});
	sock.addEventListener('close', () => {
		closeWebTransport();
		post({ t: 'status', s: 'closed' });
		resetDecoder();
		setTimeout(connect, 1000);
	});
	sock.addEventListener('message', (e: MessageEvent<string | ArrayBuffer>) => {
		if (typeof e.data === 'string') return onText(e.data);
		onBin(new Uint8Array(e.data));
	});
}

function onText(s: string) {
	let m: ServerMessage;
	try {
		m = JSON.parse(s);
	} catch {
		return;
	}
	if (m.t === 'ping') {
		sendControl(cmd.pong(m.s));
		return;
	}
	if (m.t === 'close') {
		try {
			ws?.close();
		} catch {}
		return;
	}
	if (m.t === 'hello') {
		if (canvas && m.w > 0 && m.h > 0) {
			if (canvas.width !== m.w || canvas.height !== m.h) {
				canvas.width = m.w;
				canvas.height = m.h;
				if (gpuRenderer) gpuRenderer.configure();
			}
			layout = m.stripes && m.stripes.length ? m.stripes : [[0, m.h]];
			resetDecoder();
		}
		if (m.webtransport) {
			tryWebTransport(m.webtransport);
		}
	}
	post(m);
}

function resetDecoder() {
	for (const sd of stripes)
		if (sd.dec && sd.dec.state !== 'closed') {
			try {
				sd.dec.close();
			} catch {}
		}
	stripes.length = 0;
	for (const f of frames.values()) for (const g of f.got) g.frame.close();
	frames.clear();
	order.length = 0;
}

function requestKeyframe() {
	const now = performance.now();
	if (now - kfRequested > 500) {
		kfRequested = now;
		sendControl(cmd.keyframe);
	}
}

// ---- SPS codec string parsing (H.264 + H.264 4:4:4 + HEVC) ----

const hex2 = (x: number) => x.toString(16).padStart(2, '0');

function stripEpb(nal: Uint8Array): Uint8Array {
	const out: number[] = [];
	for (let i = 0; i < nal.length; i++) {
		if (i >= 2 && nal[i] === 3 && nal[i - 1] === 0 && nal[i - 2] === 0) continue;
		out.push(nal[i]);
	}
	return new Uint8Array(out);
}

function reverseBits32(v: number): number {
	let r = 0;
	for (let i = 0; i < 32; i++) {
		r = (r << 1) | ((v >>> i) & 1);
	}
	return r >>> 0;
}

function codecFromH264Sps(d: Uint8Array): string | null {
	for (let i = 0; i + 6 < d.length; i++) {
		if (
			d[i] === 0 &&
			d[i + 1] === 0 &&
			d[i + 2] === 1 &&
			(d[i + 3] & 0x1f) === 7
		) {
			return 'avc1.' + hex2(d[i + 4]) + hex2(d[i + 5]) + hex2(d[i + 6]);
		}
	}
	return null;
}

function codecFromHevcSps(d: Uint8Array): string | null {
	for (let i = 0; i + 16 < d.length; i++) {
		if (d[i] === 0 && d[i + 1] === 0 && d[i + 2] === 1) {
			const nalType = (d[i + 3] >>> 1) & 0x3f;
			if (nalType !== 33) continue;
			let end = Math.min(d.length, i + 3 + 36);
			for (let j = i + 5; j + 2 < end; j++) {
				if (d[j] === 0 && d[j + 1] === 0 && (d[j + 2] === 1 || d[j + 2] === 0)) {
					end = j;
					break;
				}
			}
			const rbsp = stripEpb(d.subarray(i + 5, end));
			if (rbsp.length < 13) continue;
			const b1 = rbsp[1];
			const profileSpace = (b1 >>> 6) & 0x03;
			const tierFlag = (b1 >>> 5) & 0x01;
			const profileIdc = b1 & 0x1f;
			const compat =
				((rbsp[2] << 24) | (rbsp[3] << 16) | (rbsp[4] << 8) | rbsp[5]) >>> 0;
			const compatHex = reverseBits32(compat).toString(16);
			const levelIdc = rbsp[12];
			const spaceStr = ['', 'A', 'B', 'C'][profileSpace] || '';
			const tierStr = tierFlag ? 'H' : 'L';
			const constraints = Array.from(rbsp.subarray(6, 12));
			while (constraints.length > 1 && constraints[constraints.length - 1] === 0) {
				constraints.pop();
			}
			const cStr = constraints.map((c) => c.toString(16).toUpperCase()).join('.');
			// Annex-B in-band parameter sets use `hev1.` per WebCodecs HEVC registration.
			return `hev1.${spaceStr}${profileIdc}.${compatHex}.${tierStr}${levelIdc}.${cStr}`;
		}
	}
	return null;
}

function codecForKeyframe(data: Uint8Array, codecId: number): string {
	if (codecId === WireCodec.Hevc) {
		return codecFromHevcSps(data) || 'hev1.1.6.L153.B0';
	}
	if (codecId === WireCodec.H264_444) {
		return codecFromH264Sps(data) || 'avc1.f40034';
	}
	return codecFromH264Sps(data) || 'avc1.640034';
}

async function probeSupportedCodecs() {
	const check = async (
		codec: string,
		hw: HardwareAcceleration
	): Promise<boolean> => {
		try {
			const res = await VideoDecoder.isConfigSupported({
				codec,
				optimizeForLatency: true,
				hardwareAcceleration: hw,
			});
			return !!res.supported;
		} catch {
			return false;
		}
	};
	const [h264Hw, h264Any, hevcHw, hevcAny, h264_444] = await Promise.all([
		check('avc1.640033', 'prefer-hardware'),
		check('avc1.640033', 'no-preference'),
		check('hev1.1.6.L153.B0', 'prefer-hardware'),
		check('hvc1.1.6.L153.B0', 'prefer-hardware'),
		check('avc1.f40033', 'no-preference'),
	]);
	supportedCodecs = {
		h264: h264Hw || h264Any,
		h264Hw,
		hevc: hevcHw || hevcAny,
		hevcHw: hevcHw || hevcAny,
		h264_444,
	};
	post({ t: 'codecs', supported: supportedCodecs });
}

function stripeState(i: number): StripeState {
	return (
		stripes[i] ||
		(stripes[i] = {
			dec: null,
			codec: null,
			hwDecode: false,
			waitingKey: true,
			ts: 0,
			ids: new Map(),
		})
	);
}

function shouldPreferHardware(codecId: number): boolean {
	if (codecId === WireCodec.Hevc) return supportedCodecs.hevcHw;
	if (codecId === WireCodec.H264) return supportedCodecs.h264Hw;
	return false;
}

function makeDecoder(i: number, codec: string, preferHw: boolean): VideoDecoder {
	const sd = stripeState(i);
	sd.hwDecode = preferHw;
	const dec = new VideoDecoder({
		output: (frame) => {
			const id = sd.ids.get(frame.timestamp);
			sd.ids.delete(frame.timestamp);
			const f = id === undefined ? undefined : frames.get(id);
			if (!f) {
				frame.close();
				return;
			}
			f.got.push({ i, y: layout[i] ? layout[i][0] : 0, frame });
			flush();
		},
		error: (e) => {
			post({ t: 'log', s: `stripe ${i} decoder error (${codec}): ${e.message}` });
			if (codec.startsWith('hev1.') || codec.startsWith('hvc1.')) {
				// If HEVC fails to decode on this browser/GPU, fall back cleanly to H.264.
				supportedCodecs.hevc = false;
				supportedCodecs.hevcHw = false;
				post({ t: 'codecs', supported: supportedCodecs });
				sendControl(cmd.caps(supportedCodecs.h264, false, supportedCodecs.h264_444));
				sendControl(cmd.config({ codec: 'h264' }));
			} else if (preferHw && codec.startsWith('avc1.')) {
				supportedCodecs.h264Hw = false;
			}
			resetDecoder();
			requestKeyframe();
		},
	});
	dec.configure({
		codec,
		optimizeForLatency: true,
		hardwareAcceleration: preferHw ? 'prefer-hardware' : 'no-preference',
	});
	return dec;
}

/** Present every complete frame at the head of the queue. */
function flush() {
	while (order.length) {
		const id = order[0];
		const f = frames.get(id);
		if (f && f.got.length < f.need) return;
		order.shift();
		frames.delete(id);
		if (!f) continue;
		if (f.got.length) {
			if (presentToMain) {
				post(
					{ t: 'frames', parts: f.got },
					f.got.map((g) => g.frame)
				);
			} else {
				for (const g of f.got) {
					if (!noDraw && canvas) {
						if (gpuRenderer && layout.length <= 1) {
							try {
								gpuRenderer.draw(g.frame, sharpenAmount);
							} catch (e) {
								post({ t: 'log', s: 'WebGPU draw error: ' + e });
								gpuRenderer = null;
							}
						} else if (glRenderer) {
							glRenderer.draw(g.frame, g.y, canvas.width, canvas.height, sharpenAmount);
						} else if (ctx2d) {
							ctx2d.drawImage(g.frame, 0, g.y);
						}
					}
					g.frame.close();
				}
			}
		}
		sendControl(cmd.ack(id));
		st.frames++;
		st.decodeMs += performance.now() - f.t0;
	}
}

function onVideo(b: Uint8Array) {
	const h = parseVideoHeader(b);
	const data = b.subarray(VIDEO_HEADER_BYTES);
	st.bytes += b.length;
	let f = frames.get(h.frame);
	if (!f) {
		f = { need: h.parts, got: [], t0: performance.now() };
		frames.set(h.frame, f);
		order.push(h.frame);
		st.pipeMs += h.pipe / 10;
	}
	const sd = stripeState(h.stripe);
	if (sd.waitingKey && !h.key) {
		f.need--;
		st.dropped++;
		requestKeyframe();
		flush();
		return;
	}
	if (h.key) {
		const codec = codecForKeyframe(data, h.codecId);
		const preferHw = shouldPreferHardware(h.codecId);
		if (
			!sd.dec ||
			sd.dec.state === 'closed' ||
			codec !== sd.codec ||
			preferHw !== sd.hwDecode
		) {
			if (sd.dec && sd.dec.state !== 'closed') {
				try {
					sd.dec.close();
				} catch {}
			}
			sd.codec = codec;
			sd.ids.clear();
			try {
				sd.dec = makeDecoder(h.stripe, codec, preferHw);
			} catch (e) {
				post({ t: 'log', s: `configure failed (${codec}): ${e}` });
				f.need--;
				flush();
				return;
			}
		}
		sd.waitingKey = false;
	}
	const ts = ++sd.ts;
	sd.ids.set(ts, h.frame);
	try {
		sd.dec!.decode(
			new EncodedVideoChunk({
				type: h.key ? 'key' : 'delta',
				timestamp: ts,
				data,
			})
		);
	} catch (e) {
		post({ t: 'log', s: 'decode threw ' + e });
		resetDecoder();
		requestKeyframe();
	}
}

function onAudio(b: Uint8Array) {
	const port = audioPort;
	if (!port || typeof AudioDecoder === 'undefined') return;
	if (!audioDecoder) {
		audioDecoder = new AudioDecoder({
			output: (ad) => {
				const n = ad.numberOfFrames;
				const chunk: PcmChunk = {
					l: new Float32Array(n),
					r: new Float32Array(n),
				};
				ad.copyTo(chunk.l, { planeIndex: 0, format: 'f32-planar' });
				if (ad.numberOfChannels > 1)
					ad.copyTo(chunk.r, { planeIndex: 1, format: 'f32-planar' });
				else chunk.r.set(chunk.l);
				ad.close();
				port.postMessage(chunk, [chunk.l.buffer, chunk.r.buffer]);
			},
			error: () => {
				audioDecoder = null;
			},
		});
		audioDecoder.configure({
			codec: 'opus',
			sampleRate: 48000,
			numberOfChannels: 2,
		});
	}
	audioTs += 10000;
	try {
		audioDecoder.decode(
			new EncodedAudioChunk({
				type: 'key',
				timestamp: audioTs,
				data: b.subarray(1),
			})
		);
	} catch {}
}

setInterval(() => {
	const now = performance.now();
	const dt = (now - st.lastReport) / 1000;
	const n = st.frames;
	const stats: Stats = {
		t: 'stats',
		fps: n / dt,
		kbps: (st.bytes * 8) / 1000 / dt,
		decodeMs: n ? st.decodeMs / n : 0,
		pipeMs: n ? st.pipeMs / n : 0,
		codec: stripes[0]?.codec ?? null,
		hwDecode: stripes[0]?.hwDecode ?? false,
		stripes: layout.length,
		dropped: st.dropped,
		queue: order.length,
		renderer: presentToMain
			? 'video'
			: gpuRenderer && layout.length <= 1
				? 'webgpu'
				: glRenderer
					? 'webgl2'
					: '2d',
		transport: wt && !wt.closed ? 'wt' : 'ws',
	};
	post(stats);
	st.frames = 0;
	st.bytes = 0;
	st.decodeMs = 0;
	st.pipeMs = 0;
	st.lastReport = now;
}, 1000);

self.addEventListener('message', (e: MessageEvent<ToWorker>) => {
	const m = e.data;
	switch (m.t) {
		case 'init':
			canvas = m.canvas;
			url = m.url;
			presentToMain = m.presentToMain;
			sharpenAmount = m.sharpen ?? 0;
			Promise.all([initRenderer(canvas), probeSupportedCodecs()]).then(() => {
				connect();
			});
			break;
		case 'send':
			sendControl(m.d);
			break;
		case 'sendBin':
			sendBinary(m.d);
			break;
		case 'video':
			if (wantVideo !== m.on) {
				wantVideo = m.on;
				if (m.on) resetDecoder();
				sendControl(cmd.video(m.on));
			}
			break;
		case 'audioPort':
			audioPort = m.port;
			wantAudio = true;
			sendControl(cmd.audio(true));
			break;
		case 'sharpen':
			sharpenAmount = Math.max(0, Math.min(1, m.amount));
			break;
	}
});
