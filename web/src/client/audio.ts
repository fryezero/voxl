// Desktop audio: the worker decodes Opus and posts PCM straight to the player worklet
// over a MessageChannel, routed through a GainNode for mute/volume control.
import type { App } from './app';

const VOL_KEY = 'voxl-audio-vol';
const MUTE_KEY = 'voxl-audio-mute';

export interface AudioControl {
	start(): Promise<void>;
	setVolume(v: number): void;
	setMuted(m: boolean): void;
	getVolume(): number;
	isMuted(): boolean;
}

export function createAudio(app: App): AudioControl {
	let started = false;
	let ac: AudioContext | null = null;
	let gain: GainNode | null = null;
	let volume = 1;
	let muted = false;
	try {
		const savedVol = Number(localStorage.getItem(VOL_KEY));
		if (Number.isFinite(savedVol) && savedVol >= 0 && savedVol <= 1)
			volume = savedVol;
		muted = localStorage.getItem(MUTE_KEY) === '1';
	} catch {}

	function applyGain() {
		if (gain) gain.gain.value = muted ? 0 : volume;
	}

	/** Starts (or resumes) playback; browsers only allow it after a user gesture. */
	async function start() {
		if (ac && ac.state === 'suspended') {
			ac.resume().catch(() => {});
			return;
		}
		if (started || typeof AudioDecoder === 'undefined') return;
		started = true;
		try {
			ac = new AudioContext({ latencyHint: 'interactive', sampleRate: 48000 });
			await ac.audioWorklet.addModule('audio.js');
			const node = new AudioWorkletNode(ac, 'pcm-player', {
				outputChannelCount: [2],
			});
			gain = ac.createGain();
			applyGain();
			node.connect(gain);
			gain.connect(ac.destination);
			const ch = new MessageChannel();
			node.port.postMessage({ port: ch.port2 }, [ch.port2]);
			app.post({ t: 'audioPort', port: ch.port1 }, [ch.port1]);
			if (ac.state !== 'running') ac.resume().catch(() => {});
		} catch (err) {
			console.warn('[voxl] audio unavailable', err);
		}
	}

	function setVolume(v: number) {
		volume = Math.max(0, Math.min(1, v));
		if (volume > 0 && muted) muted = false;
		applyGain();
		try {
			localStorage.setItem(VOL_KEY, String(volume));
			localStorage.setItem(MUTE_KEY, muted ? '1' : '0');
		} catch {}
	}

	function setMuted(m: boolean) {
		muted = m;
		applyGain();
		try {
			localStorage.setItem(MUTE_KEY, muted ? '1' : '0');
		} catch {}
	}

	return {
		start,
		setVolume,
		setMuted,
		getVolume: () => volume,
		isMuted: () => muted,
	};
}
