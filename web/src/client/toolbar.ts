// Toolbar (top right on hover; bottom right and always visible on touch devices):
// display picker, on-screen keyboard, trackpad mode, files, microphone, settings
// popover (quality preset, codec, fps, sharpening, key swap, audio volume, stats,
// shortcut strip) and fullscreen button.
import { cmd } from '../protocol';
import type { EncoderInfo, Hello, SupportedCodecs } from '../protocol';
import type { App } from './app';
import { el } from './app';
import type { AudioControl } from './audio';
import type { ModSwapMode } from './keyboard';

const TRACKPAD_KEY = 'voxl-trackpad';
const SHARP_KEY = 'voxl-sharpen';
const STATS_KEY = 'voxl-stats';
const SHORTCUTS_KEY = 'voxl-shortcuts';

const SHORTCUTS: Record<string, number[]> = {
	esc: [0xff1b],
	tab: [0xff09],
	'cmd-space': [0xffeb, 0x20],
	'cmd-tab': [0xffeb, 0xff09],
	'cmd-c': [0xffeb, 0x63],
	'cmd-v': [0xffeb, 0x76],
	'ctrl-c': [0xffe3, 0x63],
};

export interface ToolbarHooks {
	onFullscreenChange: () => void;
	onTrackpad: (on: boolean) => void;
	onSharpen: (amount: number) => void;
	onStatsVisible: (on: boolean) => void;
	onSwapMode: (mode: ModSwapMode) => void;
	getSwapMode: () => ModSwapMode;
	sendCombo: (keysyms: number[]) => void;
	audio: AudioControl;
	statsParam: boolean;
}

export interface ToolbarHandle {
	onHello(hello: Hello): void;
	onSupportedCodecs(supported: SupportedCodecs): void;
	initialSharpen(): number;
}

export function setupToolbar(app: App, hooks: ToolbarHooks): ToolbarHandle {
	const { tools, kbd } = app;
	const kbBtn = el<HTMLButtonElement>('kb-btn');
	const tpBtn = el<HTMLButtonElement>('tp-btn');
	const fsBtn = el<HTMLButtonElement>('fs-btn');
	const picker = el('display-picker');
	const displayBtn = el<HTMLButtonElement>('display-btn');
	const displayLabel = el('display-label');
	const menu = el('display-menu');
	const settingsBtn = el<HTMLButtonElement>('settings-btn');
	const settingsMenu = el('settings-menu');
	const settingsWrap = el('settings-wrap');
	const shortcutBar = el('shortcut-bar');
	let selected = 0;
	const options = () => [...menu.children] as HTMLElement[];

	function syncMenuOpenClass() {
		tools.classList.toggle('menu-open', !menu.hidden || !settingsMenu.hidden);
	}

	function openDisplayMenu() {
		closeSettingsMenu(false);
		menu.hidden = false;
		displayBtn.setAttribute('aria-expanded', 'true');
		syncMenuOpenClass();
		menu
			.querySelector<HTMLElement>('[aria-selected="true"]')
			?.focus({ preventScroll: true });
	}
	function closeDisplayMenu(toDesktop: boolean) {
		if (menu.hidden) return;
		menu.hidden = true;
		displayBtn.setAttribute('aria-expanded', 'false');
		syncMenuOpenClass();
		if (toDesktop && !tools.classList.contains('touch'))
			kbd.focus({ preventScroll: true });
	}

	function openSettingsMenu() {
		closeDisplayMenu(false);
		settingsMenu.hidden = false;
		settingsBtn.setAttribute('aria-expanded', 'true');
		settingsBtn.classList.add('on');
		syncMenuOpenClass();
	}
	function closeSettingsMenu(toDesktop: boolean) {
		if (settingsMenu.hidden) return;
		settingsMenu.hidden = true;
		settingsBtn.setAttribute('aria-expanded', 'false');
		settingsBtn.classList.remove('on');
		syncMenuOpenClass();
		if (toDesktop && !tools.classList.contains('touch'))
			kbd.focus({ preventScroll: true });
	}

	function pick(option: HTMLElement) {
		const id = Number(option.dataset.id);
		if (id !== selected) {
			app.send(cmd.releaseAll);
			app.send(cmd.display(id));
			displayBtn.disabled = true;
		}
		closeDisplayMenu(true);
	}

	displayBtn.addEventListener('click', () =>
		menu.hidden ? openDisplayMenu() : closeDisplayMenu(true)
	);
	settingsBtn.addEventListener('click', () =>
		settingsMenu.hidden ? openSettingsMenu() : closeSettingsMenu(true)
	);
	displayBtn.addEventListener('keydown', (e) => {
		if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
		e.preventDefault();
		openDisplayMenu();
	});
	menu.addEventListener('keydown', (e) => {
		const all = options();
		const i = all.indexOf(document.activeElement as HTMLElement);
		const n = all.length;
		const move = (to: number) => all[to]?.focus({ preventScroll: true });
		switch (e.key) {
			case 'ArrowDown':
				move((i + 1) % n);
				break;
			case 'ArrowUp':
				move(i < 0 ? n - 1 : (i - 1 + n) % n);
				break;
			case 'Home':
				move(0);
				break;
			case 'End':
				move(n - 1);
				break;
			case 'Enter':
			case ' ':
				if (all[i]) pick(all[i]);
				break;
			case 'Escape':
			case 'Tab':
				closeDisplayMenu(true);
				break;
			default:
				return;
		}
		e.preventDefault();
		e.stopPropagation();
	});
	menu.addEventListener('pointermove', (e) => {
		const option = (e.target as Element).closest<HTMLElement>('.option');
		if (option && document.activeElement !== option)
			option.focus({ preventScroll: true });
	});
	menu.addEventListener('pointerleave', () =>
		menu.focus({ preventScroll: true })
	);
	menu.addEventListener('click', (e) => {
		const option = (e.target as Element).closest<HTMLElement>('.option');
		if (option) pick(option);
	});
	document.addEventListener(
		'pointerdown',
		(e) => {
			const target = e.target as Node;
			if (!picker.contains(target)) closeDisplayMenu(false);
			if (!settingsWrap.contains(target)) closeSettingsMenu(false);
		},
		true
	);

	let hideTimer: ReturnType<typeof setTimeout> | undefined;
	function show(ms: number) {
		tools.classList.add('show');
		clearTimeout(hideTimer);
		if (ms) hideTimer = setTimeout(() => tools.classList.remove('show'), ms);
	}
	const touch = matchMedia('(pointer: coarse)').matches;
	if (touch) {
		tools.classList.add('touch');
		show(0);
	} else
		document.addEventListener('pointermove', (e) => {
			if (
				e.pointerType === 'mouse' &&
				e.clientY < 56 &&
				e.clientX > window.innerWidth - 220
			)
				show(2500);
		});
	tools.addEventListener('pointerdown', (e) => e.stopPropagation());
	shortcutBar.addEventListener('pointerdown', (e) => e.stopPropagation());

	// ---- Segmented settings controls ----

	function wireSeg(id: string, onPick: (val: string) => void) {
		const root = el(id);
		const setActive = (val: string) => {
			for (const b of root.querySelectorAll<HTMLButtonElement>('button')) {
				b.classList.toggle('on', b.dataset.val === val);
			}
		};
		root.addEventListener('click', (e) => {
			const b = (e.target as Element).closest<HTMLButtonElement>('button');
			if (!b || b.disabled || !b.dataset.val) return;
			setActive(b.dataset.val);
			onPick(b.dataset.val);
		});
		return { root, setActive };
	}

	const presetSeg = wireSeg('set-preset', (val) => {
		app.send(cmd.config({ preset: val }));
	});
	const codecSeg = wireSeg('set-codec', (val) => {
		app.send(cmd.config({ codec: val }));
	});
	const fpsSeg = wireSeg('set-fps', (val) => {
		app.send(cmd.config({ fps: Number(val) }));
	});
	const swapSeg = wireSeg('set-swap', (val) => {
		if (val === 'auto' || val === 'on' || val === 'off') hooks.onSwapMode(val);
	});
	swapSeg.setActive(hooks.getSwapMode());

	// ---- Audio mute + volume ----
	const audioRow = el('set-audio-row');
	const muteBtn = el<HTMLButtonElement>('set-mute');
	const muteWaves = el('mute-waves');
	const volSlider = el<HTMLInputElement>('set-vol');
	function syncAudioUi() {
		const muted = hooks.audio.isMuted() || hooks.audio.getVolume() <= 0.001;
		muteWaves.style.opacity = muted ? '0.2' : '1';
		muteBtn.classList.toggle('on', !muted);
		volSlider.value = String(Math.round(hooks.audio.getVolume() * 100));
	}
	muteBtn.addEventListener('click', () => {
		hooks.audio.start();
		hooks.audio.setMuted(!hooks.audio.isMuted());
		syncAudioUi();
	});
	volSlider.addEventListener('input', () => {
		hooks.audio.start();
		hooks.audio.setVolume(Number(volSlider.value) / 100);
		syncAudioUi();
	});
	syncAudioUi();

	// ---- Text sharpening (WebGL CAS) ----
	const sharpCheck = el<HTMLInputElement>('set-sharp');
	let sharpOn = false;
	try {
		sharpOn = localStorage.getItem(SHARP_KEY) === '1';
	} catch {}
	sharpCheck.checked = sharpOn;
	sharpCheck.addEventListener('change', () => {
		sharpOn = sharpCheck.checked;
		try {
			localStorage.setItem(SHARP_KEY, sharpOn ? '1' : '0');
		} catch {}
		hooks.onSharpen(sharpOn ? 0.65 : 0);
	});

	// ---- Stats overlay toggle ----
	const statsCheck = el<HTMLInputElement>('set-stats');
	let statsOn = hooks.statsParam;
	try {
		if (!statsOn) statsOn = localStorage.getItem(STATS_KEY) === '1';
	} catch {}
	statsCheck.checked = statsOn;
	hooks.onStatsVisible(statsOn);
	statsCheck.addEventListener('change', () => {
		statsOn = statsCheck.checked;
		try {
			localStorage.setItem(STATS_KEY, statsOn ? '1' : '0');
		} catch {}
		hooks.onStatsVisible(statsOn);
	});

	// ---- Quick shortcuts bar ----
	const shortcutsCheck = el<HTMLInputElement>('set-shortcuts');
	let shortcutsOn = false;
	try {
		shortcutsOn = localStorage.getItem(SHORTCUTS_KEY) === '1';
	} catch {}
	function syncShortcutBar() {
		shortcutBar.hidden = !shortcutsOn || app.readOnly;
		shortcutsCheck.checked = shortcutsOn;
	}
	shortcutsCheck.addEventListener('change', () => {
		shortcutsOn = shortcutsCheck.checked;
		try {
			localStorage.setItem(SHORTCUTS_KEY, shortcutsOn ? '1' : '0');
		} catch {}
		syncShortcutBar();
	});
	shortcutBar.addEventListener('click', (e) => {
		const b = (e.target as Element).closest<HTMLButtonElement>('button');
		const combo = b?.dataset.combo;
		if (combo && SHORTCUTS[combo]) {
			hooks.sendCombo(SHORTCUTS[combo]);
			if (!touch) kbd.focus({ preventScroll: true });
		}
	});
	syncShortcutBar();

	// ---- Keyboard, trackpad, fullscreen ----
	kbBtn.addEventListener('click', () => {
		if (document.activeElement === kbd && kbd.dataset.soft) {
			kbd.blur();
			delete kbd.dataset.soft;
		} else {
			kbd.dataset.soft = '1';
			kbd.focus({ preventScroll: true });
		}
	});

	let trackpad = false;
	try {
		trackpad = localStorage.getItem(TRACKPAD_KEY) === '1';
	} catch {}
	function applyTrackpad() {
		const on = trackpad && touch && !app.readOnly;
		tpBtn.classList.toggle('on', on);
		tpBtn.setAttribute('aria-pressed', String(on));
		hooks.onTrackpad(on);
	}
	tpBtn.addEventListener('click', () => {
		trackpad = !trackpad;
		try {
			if (trackpad) localStorage.setItem(TRACKPAD_KEY, '1');
			else localStorage.removeItem(TRACKPAD_KEY);
		} catch {}
		applyTrackpad();
	});
	applyTrackpad();

	if (!document.fullscreenEnabled) fsBtn.style.display = 'none';
	fsBtn.addEventListener('click', () => {
		if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
		else
			document.documentElement
				.requestFullscreen({ navigationUI: 'hide' })
				.catch(() => {});
	});
	document.addEventListener('fullscreenchange', () => {
		const kl = navigator.keyboard;
		if (document.fullscreenElement) kl?.lock().catch(() => {});
		else kl?.unlock();
		fsBtn.classList.toggle('on', !!document.fullscreenElement);
		hooks.onFullscreenChange();
	});

	function applyEncoderInfo(enc?: EncoderInfo) {
		if (!enc) return;
		presetSeg.setActive(enc.preset || 'balanced');
		codecSeg.setActive(enc.codec || 'h264');
		const fpsStr =
			enc.fps >= 110 ? '120' : enc.fps >= 80 ? '100' : enc.fps <= 40 ? '30' : '60';
		fpsSeg.setActive(fpsStr);
	}

	return {
		initialSharpen: () => (sharpOn ? 0.65 : 0),
		onSupportedCodecs(supported) {
			for (const b of codecSeg.root.querySelectorAll<HTMLButtonElement>('button')) {
				const v = b.dataset.val;
				if (v === 'hevc') {
					b.disabled = !supported.hevc;
					b.title = supported.hevc
						? 'HEVC hardware encoding (lower bitrate)'
						: 'Not supported by this browser';
				} else if (v === 'h264-444') {
					b.disabled = !supported.h264_444;
					b.title = supported.h264_444
						? 'Chroma 4:4:4 for razor-sharp colored text (CPU)'
						: 'Not supported by this browser';
				}
			}
		},
		onHello(hello) {
			applyTrackpad();
			syncShortcutBar();
			closeDisplayMenu(false);
			audioRow.hidden = !hello.audio;
			applyEncoderInfo(hello.encoder);
			for (const seg of [presetSeg, codecSeg, fpsSeg]) {
				for (const b of seg.root.querySelectorAll<HTMLButtonElement>('button')) {
					if (app.readOnly) b.disabled = true;
				}
			}
			const info = hello.displays;
			picker.hidden = !info || info.available.length < 2 || app.readOnly;
			displayBtn.disabled = false;
			selected = info?.selected ?? 0;
			const available = info?.available ?? [];
			displayLabel.textContent =
				available.find((d) => d.id === selected)?.name ?? '';
			menu.replaceChildren(
				...available.map((d) => {
					const option = document.createElement('div');
					option.className = 'option';
					option.setAttribute('role', 'option');
					option.setAttribute('aria-selected', String(d.id === selected));
					option.tabIndex = -1;
					option.dataset.id = String(d.id);
					option.textContent = d.name;
					return option;
				})
			);
		},
	};
}
