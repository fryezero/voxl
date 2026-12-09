// Main thread: layout, input capture, cursor, clipboard, files, microphone and audio.
// Video decode/paint (WebGL2 CAS) and sockets (WS + optional WebTransport) live in worker.ts.
import { cmd } from '../protocol';
import type { EncoderInfo, FromWorker, ToWorker } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { createAudio } from './audio';
import { createClipboard } from './clipboard';
import { createCursor } from './cursor';
import { createFiles, fetchFilesConfig } from './files';
import { setupKeyboard } from './keyboard';
import { createMic } from './mic';
import { setupPointer } from './pointer';
import { createResize } from './resize';
import { setupToolbar } from './toolbar';
import { createVideo } from './video';
import { createZoom } from './zoom';

const READ_ONLY_COMMANDS = new Set(['a', 'v', 'au', 'kf', 'po', 'cap']);

function blocksInput(app: App, command: string): boolean {
	return (
		(app.readOnly || !app.desk.w) &&
		!READ_ONLY_COMMANDS.has(command.split(',')[0])
	);
}

/** --mode=files: the page is only the file browser; no stream, worker or input. */
function filesOnly() {
	const statusEl = el('status');
	statusEl.style.display = 'none';
	const files = createFiles(
		{
			tools: el('tools'),
			kbd: el<HTMLTextAreaElement>('kbd'),
			surface: el('surface'),
			readOnly: false,
			desk: { w: 0, h: 0 },
		},
		{ standalone: true }
	);
	const load = async () => {
		try {
			files.setup(await fetchFilesConfig());
			statusEl.style.display = 'none';
		} catch {
			statusEl.style.display = '';
			statusEl.textContent = 'Can’t reach the computer. Retrying…';
			setTimeout(load, 3000);
		}
	};
	void load();
}

function main() {
	// The server marks the page in file transfer mode (index_html in src/server.rs).
	if (document.body.classList.contains('files-only')) return filesOnly();
	const canvas = el<HTMLCanvasElement>('screen');
	const statusEl = el('status');
	const statsEl = el('stats');
	const params = new URLSearchParams(location.search);
	window.fps = 0;
	window.voxlStats = {};

	if (!window.isSecureContext) {
		statusEl.textContent =
			'voxl needs HTTPS or localhost: browsers only decode video on secure pages. Serve it over HTTPS, or forward the port and open localhost.';
		return;
	}
	if (!('VideoDecoder' in window) || !canvas.transferControlToOffscreen) {
		statusEl.textContent =
			'This browser lacks WebCodecs/OffscreenCanvas support.';
		return;
	}

	const wsUrl = new URL('ws', location.href);
	wsUrl.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
	wsUrl.search = location.search;
	const worker = new Worker('worker.js' + location.search);
	const post = (m: ToWorker, transfer: Transferable[] = []) =>
		worker.postMessage(m, transfer);
	const app: App = {
		worker,
		post,
		send: (d) => {
			if (!blocksInput(app, d)) post({ t: 'send', d });
		},
		sendBin: (type, bytes) => {
			if (app.readOnly || !app.desk.w) return;
			const msg = new Uint8Array(bytes.byteLength + 1);
			msg[0] = type;
			msg.set(bytes, 1);
			post({ t: 'sendBin', d: msg.buffer }, [msg.buffer]);
		},
		surface: el('surface'),
		kbd: el<HTMLTextAreaElement>('kbd'),
		tools: el('tools'),
		isMac: /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent),
		remoteMac: false,
		readOnly: false,
		inIframe: window !== window.top,
		desk: { w: 0, h: 0 },
		view: { scale: 1 },
	};

	const cursor = createCursor(app);
	const zoom = createZoom(app);
	// Default to worker WebGL2 OffscreenCanvas (zero-copy GPU + CAS sharpening);
	// pass ?present=video to force the legacy <video> element path.
	const useVideo =
		params.get('present') === 'video' &&
		typeof MediaStreamTrackGenerator !== 'undefined';
	const video = createVideo(app, canvas, useVideo, () => {
		cursor.apply();
		zoom.fit();
	});
	const clipboard = createClipboard(app);
	const audio = createAudio(app);
	const onInteract = () => {
		audio.start();
		clipboard.flush();
	};
	const pointer = setupPointer(app, zoom, onInteract);
	const keyboard = setupKeyboard(app, clipboard, onInteract);

	let showStats = params.has('stats');
	let encInfo: EncoderInfo | undefined;

	const toolbar = setupToolbar(app, {
		onFullscreenChange: video.layout,
		onTrackpad: pointer.setTrackpad,
		onSharpen: (amount) => post({ t: 'sharpen', amount }),
		onStatsVisible: (on) => {
			showStats = on;
			statsEl.style.display = on ? 'block' : 'none';
		},
		onSwapMode: keyboard.setSwapMode,
		getSwapMode: keyboard.getSwapMode,
		sendCombo: keyboard.sendCombo,
		audio,
		statsParam: params.has('stats'),
	});

	const files = createFiles(app);
	const mic = createMic(app);
	const resize = createResize(app);

	const offscreen = canvas.transferControlToOffscreen();
	post(
		{
			t: 'init',
			canvas: offscreen,
			url: wsUrl.href,
			presentToMain: useVideo,
			sharpen: toolbar.initialSharpen(),
		},
		[offscreen]
	);

	// Stop video when nobody can see it.
	let videoOn: boolean | null = null;
	function updateVisibility(force = false) {
		const on =
			!document.hidden && window.innerWidth > 0 && window.innerHeight > 0;
		if (on !== videoOn || force) {
			videoOn = on;
			post({ t: 'video', on });
		}
	}
	document.addEventListener('visibilitychange', () => {
		updateVisibility();
		if (document.hidden) app.send(cmd.releaseAll);
	});
	window.addEventListener('resize', () => {
		video.layout();
		updateVisibility();
	});
	updateVisibility();

	worker.addEventListener('message', (e: MessageEvent<FromWorker>) => {
		const m = e.data;
		switch (m.t) {
			case 'frames':
				video.present(m.parts);
				break;
			case 'codecs':
				toolbar.onSupportedCodecs(m.supported);
				break;
			case 'hello':
				app.desk.w = m.w;
				app.desk.h = m.h;
				app.remoteMac = m.os === 'macos';
				app.readOnly = !!m.readOnly;
				encInfo = m.encoder;
				app.tools.classList.toggle('read-only', app.readOnly);
				if (m.w > 0 && m.h > 0) {
					video.build(m.stripes && m.stripes.length ? m.stripes : [[0, m.h]]);
					video.layout();
				}
				files.setup(m.files);
				mic.setup(!!m.mic && !app.readOnly);
				toolbar.onHello(m);
				resize.setup(m.resize);
				if (m.paused) {
					statusEl.style.display = '';
					statusEl.textContent = 'Streaming paused on host Mac';
				} else {
					statusEl.style.display = 'none';
				}
				break;
			case 'status':
				if (m.s === 'closed') {
					app.desk.w = 0;
					mic.stop();
					statusEl.style.display = '';
					statusEl.textContent = 'Reconnecting…';
				}
				if (m.s === 'open') updateVisibility(true);
				break;
			case 'cursor':
				cursor.set(m.buf);
				break;
			case 'clip':
				clipboard.onRemoteText(m.d);
				break;
			case 'clipImage':
				clipboard.onRemoteImage(m.buf);
				break;
			case 'mic':
				if (!m.on) mic.stop();
				break;
			case 'stats': {
				window.fps = Math.round(m.fps);
				window.voxlStats = m;
				if (showStats) {
					statsEl.style.display = 'block';
					const encTag = encInfo ? `${encInfo.codec} (${encInfo.backend})` : '';
					const decTag = m.hwDecode ? 'HW' : 'SW';
					const renderTag = m.renderer.toUpperCase();
					const txTag = m.transport.toUpperCase();
					statsEl.textContent =
						`${m.fps.toFixed(1)} fps  ${(m.kbps / 1000).toFixed(2)} Mbps  ${renderTag} · ${txTag}\n` +
						`decode ${m.decodeMs.toFixed(1)} ms (${decTag})  server ${m.pipeMs.toFixed(1)} ms  q=${m.queue}\n` +
						`${encTag}  ${m.codec || ''}`.trim();
				}
				break;
			}
			case 'log':
				console.warn('[voxl]', m.s);
				break;
		}
	});

	audio.start();
}

main();
