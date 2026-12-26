<script lang="ts" module>
  export type Origin = { rect: DOMRect; src: string | null };
</script>

<script lang="ts">
  import { listen } from '@tauri-apps/api/event';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { onDestroy, onMount, tick } from 'svelte';
  import type { Attachment } from 'svelte/attachments';
  import { fade } from 'svelte/transition';
  import { DUR, EASE, reduced, rise } from '$lib/motion';
  import Icon, { type IconName } from './Icon.svelte';
  import Waveform from './Waveform.svelte';
  import { api, fileUrl, type ClipAudio } from '$lib/api';
  import { app } from '$lib/app.svelte';
  import { bytes, date, preciseTime } from '$lib/format';
  import type { MediaEntry } from '$lib/types';

  let {
    entry,
    list,
    onclose,
    onselect,
    origin = null,
  }: { entry: MediaEntry; list: MediaEntry[]; onclose: () => void; onselect: (e: MediaEntry) => void; origin?: Origin | null } = $props();

  let panel: HTMLElement;
  let stageEl: HTMLElement;
  let ghostEl: HTMLImageElement | null = $state(null);
  let ghostSrc = $state<string | null>(null);
  let closing = false;
  let alive = true;
  onDestroy(() => (alive = false));
  // Focus moves into the dialog; on close it goes back to the card of the
  // clip shown last, or to whatever had it before.
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;

  /** After an await: is the viewer still open on the clip the action began with?
   *  (Esc or another clip meanwhile must not be acted on.) */
  const still = (path: string) => alive && !closing && entry.path === path;

  // --- Container transform: the thumbnail grows from its card into the player.
  const aspect = () => (entry.width && entry.height ? entry.width / entry.height : 16 / 9);
  function fit(stage: DOMRect, ar: number) {
    let w = stage.width;
    let h = w / ar;
    if (h > stage.height) {
      h = stage.height;
      w = h * ar;
    }
    return new DOMRect(stage.left + (stage.width - w) / 2, stage.top + (stage.height - h) / 2, w, h);
  }
  async function fly(card: DOMRect, player: DOMRect, src: string, toCard: boolean) {
    ghostSrc = src;
    await tick();
    const g = ghostEl;
    if (!g) return;
    Object.assign(g.style, { left: `${player.left}px`, top: `${player.top}px`, width: `${player.width}px`, height: `${player.height}px` });
    const atCard = {
      transform: `translate(${card.left - player.left}px, ${card.top - player.top}px) scale(${card.width / player.width}, ${card.height / player.height})`,
      borderRadius: '6px',
    };
    const atPlayer = { transform: 'none', borderRadius: '0px' };
    const frames = toCard ? [atPlayer, atCard] : [atCard, atPlayer];
    await g.animate(frames, { duration: DUR + 80, easing: EASE, fill: 'forwards' }).finished;
  }

  onMount(async () => {
    panel.focus({ preventScroll: true });
    if (!origin || reduced()) return;
    panel.animate([{ opacity: 0, transform: 'scale(0.985)' }, { opacity: 1, transform: 'none' }], { duration: DUR, easing: EASE });
    if (origin.src) {
      await fly(origin.rect, fit(stageEl.getBoundingClientRect(), aspect()), origin.src, false);
      await ghostEl?.animate([{ opacity: 1 }, { opacity: 0 }], { duration: 180, fill: 'forwards' }).finished;
      ghostSrc = null;
    }
  });

  async function close() {
    if (closing) return;
    closing = true;
    // No thumbnail flying while the window changes size.
    const wasFull = full;
    if (wasFull) setFull(false);
    const cardEl = document.querySelector<HTMLElement>(`[data-path="${CSS.escape(entry.path)}"]`);
    const card = cardEl?.querySelector<HTMLElement>('.thumb');
    const img = card?.querySelector('img');
    if (card && !reduced() && !wasFull) {
      video?.pause();
      const player = fit(stageEl.getBoundingClientRect(), aspect());
      panel.animate([{ opacity: 1 }, { opacity: 0, transform: 'scale(0.985)' }], { duration: DUR, easing: EASE, fill: 'forwards' });
      if (img?.src) await fly(card.getBoundingClientRect(), player, img.src, true);
    }
    (cardEl ?? (opener?.isConnected ? opener : null))?.focus({ preventScroll: true });
    onclose();
  }

  let video = $state<HTMLVideoElement | null>(null);
  /** The built-in player couldn't decode this clip. */
  let playError = $state(false);
  /** The clip that failed is HEVC or AV1: a Windows extension plays it. */
  let missingCodec = $state<'hevc' | 'av1' | null>(null);
  function onVideoError(e: Event) {
    const v = e.currentTarget as HTMLVideoElement;
    failed(v.error?.code ?? 0, v.error?.message ?? '');
  }
  /** Says why the clip can't be shown and, for HEVC and AV1, what would show it. */
  function failed(code: number, message: string) {
    playError = true;
    video?.pause();
    const path = entry.path;
    api.logPlaybackError(path, code, message).catch(() => {});
    api
      .mediaCodec(path)
      .then((c) => {
        if (entry.path === path) missingCodec = !app.linux && (c === 'hevc' || c === 'av1') ? c : null;
      })
      .catch(() => {});
  }
  let current = $state(0);
  let total = $state(0);
  let start = $state(0);
  let end = $state(0);
  let trimming = $state(false);
  let busy = $state(false);
  let renaming = $state(false);
  let newName = $state('');
  let confirmDelete = $state(false);
  let confirmTimer: ReturnType<typeof setTimeout> | undefined;
  let copied = $state(false);

  async function send() {
    try {
      await api.copyMedia([entry.path]);
      copied = true;
      app.notify(app.t('gallery.pasteHint'), 'ok');
      setTimeout(() => (copied = false), 1800);
    } catch (e) {
      app.notify(String(e), 'error');
    }
  }
  let track: HTMLElement | null = $state(null);

  let isVideo = $derived(entry.kind !== 'screenshot');
  // `entry` is the object the viewer was opened with; the star follows the
  // library's current listing of it.
  let fav = $derived(!!(app.media.find((m) => m.path === entry.path) ?? entry).favorite);
  let index = $derived(list.findIndex((e) => e.path === entry.path));
  /** The clip shown: `entry` is a new object when the same clip is starred. */
  let shownPath = $derived(entry.path);

  $effect(() => {
    shownPath;
    current = 0;
    total = 0;
    start = 0;
    end = 0;
    paused = true;
    tracks = [];
    tracksOn = false;
    peekOn = false;
    peekFailed = false;
    peekT = null;
    wake();
    playError = false;
    missingCodec = null;
    trimming = false;
    renaming = false;
    confirmDelete = false;
    clearTimeout(confirmTimer);
    audio = null;
    lanes = [];
    peaks = {};
    audioFor = '';
    audioPending = false;
  });

  // --- Audio lanes: per-track volume, heard live before saving.
  type Lane = { track: number; label: string; icon: IconName; offIcon: IconName; file: string; gain: number; muted: boolean };
  let audio = $state.raw<ClipAudio | null>(null);
  let lanes = $state<Lane[]>([]);
  // Thousands of levels per track, never edited: kept out of the deeply
  // reactive lanes so they aren't wrapped in proxies.
  let peaks = $state.raw<Record<number, number[]>>({});
  let audioFor = '';
  // Preparing the tracks of a long recording takes a while: a stand-in lane
  // shows how far along (not for a quick or cached one, which would flash).
  let audioPending = $state(false);
  let audioDone = $state(0);

  async function loadAudio(path: string) {
    audioFor = path;
    audioDone = 0;
    const shown = setTimeout(() => entry.path === path && (audioPending = true), 300);
    const off = await listen<{ path: string; done: number }>('clip-audio://progress', (e) => {
      if (e.payload.path === path) audioDone = e.payload.done;
    });
    try {
      const a = await api.clipAudio(path);
      if (entry.path !== path) return;
      // GeniusClip clips: show the separate tracks (game, mic, Discord);
      // the mix, track 0, is rebuilt from them.
      const tracks = a.titles.map((_, k) => k).slice(a.mix ? 1 : 0);
      audio = a;
      peaks = Object.fromEntries(tracks.map((k) => [k, a.peaks[k] ?? []]));
      lanes = tracks
        .filter((k) => a.files[k])
        .map((k, n) => {
          const kind = a.mix ? a.titles[k] : '';
          const game = kind === 'Game';
          const mic = kind === 'Mic';
          const voice = kind === 'Voice';
          const title = a.titles[k] && a.titles[k] !== 'SoundHandler' ? a.titles[k] : app.t('trim.track', { n: n + 1 });
          return {
            track: k,
            label: game ? app.t('trim.game') : mic ? app.t('trim.mic') : voice ? app.t('trim.voice') : title,
            icon: game ? 'game' : mic ? 'mic' : voice ? 'headphones' : 'speaker',
            offIcon: mic ? 'micOff' : 'speakerOff',
            file: a.files[k],
            gain: 1,
            muted: false,
          };
        });
    } catch (e) {
      console.warn('clip audio', e);
    } finally {
      clearTimeout(shown);
      off();
      if (audioFor === path) audioPending = false;
    }
  }

  $effect(() => {
    if (trimming && isVideo && audioFor !== entry.path) audioLoad = loadAudio(entry.path);
  });

  // The buttons for switching tracks while watching. Only their titles are
  // read here: the tracks are prepared when one is first switched.
  type TrackButton = { track: number; label: string; icon: IconName; offIcon: IconName };
  let tracks = $state.raw<TrackButton[]>([]);
  /** A track was switched on this clip: the separate tracks are what is heard. */
  let tracksOn = $state(false);
  let audioLoad: Promise<void> = Promise.resolve();

  function trackButton(kind: string, track: number): TrackButton | null {
    if (kind === 'Game') return { track, label: app.t('trim.game'), icon: 'game', offIcon: 'speakerOff' };
    if (kind === 'Mic') return { track, label: app.t('trim.mic'), icon: 'mic', offIcon: 'micOff' };
    if (kind === 'Voice') return { track, label: app.t('trim.voice'), icon: 'headphones', offIcon: 'speakerOff' };
    return null;
  }

  $effect(() => {
    const path = shownPath;
    if (!isVideo) return;
    api
      .clipTracks(path)
      .then((a) => {
        if (entry.path === path && a.mix) tracks = a.titles.flatMap((kind, k) => trackButton(kind, k) ?? []);
      })
      .catch(() => {});
  });

  async function toggleTrack(track: number) {
    const path = entry.path;
    tracksOn = true;
    if (audioFor !== path) audioLoad = loadAudio(path);
    await audioLoad;
    if (entry.path !== path) return;
    if (!lanes.length) {
      // Not prepared (the log says why): the next press tries again.
      tracksOn = false;
      audioFor = '';
      return;
    }
    const lane = lanes.find((l) => l.track === track);
    if (lane) lane.muted = !lane.muted;
  }

  // While the lanes are shown, the video's own (mixed) sound is silenced in
  // the audio graph and the separate tracks play in sync through gain nodes,
  // so volume changes are heard immediately and can go above 100%.
  // The video stays connected (at zero gain): Chromium drives the video clock
  // from its audio, and an unconnected source would freeze playback.
  let actx: AudioContext | null = null;
  /** The video's own route into the graph (an element can be wired only once). */
  let videoNodes: { el: HTMLVideoElement; src: MediaElementAudioSourceNode; gain: GainNode } | null = null;
  let players = $state.raw<{ el: HTMLAudioElement; gain: GainNode; src: MediaElementAudioSourceNode }[]>([]);
  let previewing = $derived((trimming || tracksOn || lanes.some((l) => l.muted || l.gain !== 1)) && lanes.length > 0 && !!video);

  // Each clip gets a new <video>: the previous one's nodes are let go, or its
  // decoder stays alive until the viewer closes.
  function releaseVideo(el?: HTMLVideoElement) {
    if (!videoNodes || (el && videoNodes.el !== el)) return;
    videoNodes.src.disconnect();
    videoNodes.gain.disconnect();
    videoNodes = null;
  }

  $effect(() => {
    const v = video;
    return () => {
      if (!v) return;
      releaseVideo(v);
      unload(v);
    };
  });

  // Its decoder and file request end now, not at garbage collection:
  // leafing through clips must not leave the next one waiting for them.
  function unload(el: HTMLVideoElement) {
    el.removeAttribute('src');
    el.load();
  }
  const unloaded: Attachment<HTMLVideoElement> = (el) => () => unload(el);

  $effect(() => {
    if (!previewing || !video) return;
    const v = video;
    const files = lanes.map((l) => l.file);
    const ctx = (actx ??= new AudioContext());
    if (videoNodes?.el !== v) {
      releaseVideo();
      const src = ctx.createMediaElementSource(v);
      const gain = ctx.createGain();
      src.connect(gain).connect(ctx.destination);
      videoNodes = { el: v, src, gain };
    }
    const vGain = videoNodes.gain;
    vGain.gain.value = 0;
    const master = ctx.createGain();
    master.connect(ctx.destination);
    const ps = files.map((f) => {
      const el = new Audio();
      el.crossOrigin = 'anonymous';
      el.preload = 'auto';
      el.src = fileUrl(f);
      const src = ctx.createMediaElementSource(el);
      const gain = ctx.createGain();
      src.connect(gain).connect(master);
      return { el, gain, src };
    });
    players = ps;

    const volume = () => master.gain.setTargetAtTime(v.muted ? 0 : v.volume, ctx.currentTime, 0.01);
    const sync = (force: boolean) => {
      for (const p of ps) {
        if (force || Math.abs(p.el.currentTime - v.currentTime) > 0.08) p.el.currentTime = v.currentTime;
        p.el.playbackRate = v.playbackRate;
        p.el.preservesPitch = v.preservesPitch;
      }
    };
    const play = () => {
      ctx.resume();
      sync(true);
      for (const p of ps) p.el.play().catch(() => {});
    };
    const pause = () => {
      for (const p of ps) p.el.pause();
      sync(true);
    };
    const stall = () => ps.forEach((p) => p.el.pause());
    const seeked = () => sync(true);
    const drift = () => !v.paused && sync(false);
    const events: [string, () => void][] = [
      ['playing', play],
      ['pause', pause],
      ['waiting', stall],
      ['seeked', seeked],
      ['ratechange', drift],
      ['timeupdate', drift],
      ['volumechange', volume],
    ];
    for (const [n, f] of events) v.addEventListener(n, f);
    volume();
    if (!v.paused) play();
    else sync(true);

    return () => {
      for (const [n, f] of events) v.removeEventListener(n, f);
      for (const p of ps) {
        p.el.pause();
        p.src.disconnect();
        p.gain.disconnect();
        p.el.removeAttribute('src');
        p.el.load();
      }
      master.disconnect();
      players = [];
      vGain.gain.value = 1;
    };
  });

  $effect(() => {
    const ps = players;
    const ctx = actx;
    if (!ctx) return;
    lanes.forEach((l, i) => ps[i]?.gain.gain.setTargetAtTime(l.muted ? 0 : l.gain, ctx.currentTime, 0.015));
  });

  $effect(() => () => {
    actx?.close();
  });

  const clampGain = (g: number) => Math.round(Math.max(0, Math.min(2, g)) * 100) / 100;

  function setGain(l: Lane, g: number) {
    l.gain = clampGain(g);
    if (l.gain > 0) l.muted = false;
  }

  // Vertical drag on a lane sets its volume; a click without moving seeks.
  function laneDrag(l: Lane, e: PointerEvent) {
    const el = e.currentTarget as HTMLElement;
    const rect = el.getBoundingClientRect();
    const y0 = e.clientY;
    const g0 = l.gain;
    let moved = false;
    el.setPointerCapture(e.pointerId);
    const move = (ev: PointerEvent) => {
      if (!moved && Math.abs(ev.clientY - y0) < 4) return;
      moved = true;
      const g = g0 + (y0 - ev.clientY) / 70;
      setGain(l, Math.abs(g - 1) < 0.04 ? 1 : g);
    };
    const up = (ev: PointerEvent) => {
      el.removeEventListener('pointermove', move);
      el.removeEventListener('pointerup', up);
      if (!moved && video) video.currentTime = Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width)) * total;
    };
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', up);
  }

  function laneKey(l: Lane, e: KeyboardEvent) {
    if (e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return;
    e.preventDefault();
    setGain(l, l.gain + (e.key === 'ArrowUp' ? 0.05 : -0.05));
  }

  // Wheel needs a non-passive listener to keep the page from scrolling.
  const wheel =
    (l: Lane): Attachment<HTMLElement> =>
    (node) => {
      const on = (e: WheelEvent) => {
        e.preventDefault();
        setGain(l, Math.round((l.gain + (e.deltaY < 0 ? 0.05 : -0.05)) * 20) / 20);
      };
      node.addEventListener('wheel', on, { passive: false });
      return () => node.removeEventListener('wheel', on);
    };

  function trackGains(): number[] | null {
    if (!audio || !lanes.some((l) => l.muted || l.gain !== 1)) return null;
    return audio.titles.map((_, k) => {
      const l = lanes.find((x) => x.track === k);
      return l ? (l.muted ? 0 : l.gain) : 1;
    });
  }

  function loaded() {
    total = video?.duration ?? 0;
    start = 0;
    end = total;
    // The speed control stays as it is from clip to clip; each <video> starts at 1×.
    if (video) applySpeed(video);
  }

  // A video track this PC can't decode (HEVC or AV1 without the Windows
  // extension) is dropped: the sound plays over black, with no error.
  function loadedData() {
    if (video && !video.videoWidth && entry.width) failed(0, 'no video track decoded');
  }

  function go(delta: number) {
    // A save, rename or delete in progress finishes on the clip it started on.
    if (busy) return;
    const next = list[index + delta];
    if (next) onselect(next);
  }

  // --- The controls lie over the picture and fade while a clip plays undisturbed.
  const HIDE_AFTER = 2500;
  let paused = $state(true);
  let idle = $state(false);
  let overChrome = $state(false);
  let idleTimer: ReturnType<typeof setTimeout> | undefined;
  onDestroy(() => clearTimeout(idleTimer));
  function wake() {
    idle = false;
    clearTimeout(idleTimer);
    idleTimer = setTimeout(() => (idle = true), HIDE_AFTER);
  }
  let quiet = $derived(idle && isVideo && !paused && !trimming && !overChrome && !renaming && !confirmDelete && !busy && !playError);

  function togglePlay() {
    if (!video) return;
    if (video.paused) video.play().catch(() => {});
    else video.pause();
  }
  function skip(by: number) {
    if (video) video.currentTime = Math.max(0, Math.min(total, video.currentTime + by));
  }

  // The window itself goes fullscreen, with these controls in it.
  let full = $state(false);
  function setFull(on: boolean) {
    full = on;
    try {
      getCurrentWindow().setFullscreen(on).catch(() => {});
    } catch {
      /* the mock UI has no window */
    }
  }
  onDestroy(() => {
    if (full) setFull(false);
  });

  // Volume is remembered from clip to clip and between runs.
  const VOLUME_KEY = 'gc.player.volume';
  function savedVolume(): { volume?: unknown; muted?: unknown } {
    try {
      return JSON.parse(localStorage.getItem(VOLUME_KEY) ?? '{}') ?? {};
    } catch {
      return {};
    }
  }
  const saved = savedVolume();
  let volume = $state(typeof saved.volume === 'number' ? Math.max(0, Math.min(1, saved.volume)) : 1);
  let muted = $state(saved.muted === true);
  $effect(() => {
    if (video) {
      video.volume = volume;
      video.muted = muted;
    }
  });
  $effect(() => {
    try {
      localStorage.setItem(VOLUME_KEY, JSON.stringify({ volume, muted }));
    } catch {
      /* it just isn't remembered */
    }
  });

  let seekEl: HTMLElement | null = $state(null);
  const fraction = (el: HTMLElement, x: number) => {
    const r = el.getBoundingClientRect();
    return Math.max(0, Math.min(1, (x - r.left) / r.width));
  };

  function seekDrag(e: PointerEvent) {
    const el = seekEl;
    if (!el) return;
    const move = (ev: PointerEvent) => {
      if (video) video.currentTime = fraction(el, ev.clientX) * total;
    };
    move(e);
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  }

  // The frame under the pointer, from a second <video> made on the first
  // hover. Seeks don't pile up: only the newest position waits for the last.
  const PEEK_HALF = 90;
  let peekOn = $state(false);
  let peekEl: HTMLVideoElement | null = $state(null);
  let peekT = $state<number | null>(null);
  let peekX = $state(0);
  let peekFailed = $state(false);
  let peekNext: number | null = null;

  function peek(e: PointerEvent) {
    if (!seekEl || !total) return;
    const f = fraction(seekEl, e.clientX);
    const width = seekEl.getBoundingClientRect().width;
    peekT = f * total;
    peekX = Math.max(PEEK_HALF, Math.min(width - PEEK_HALF, f * width));
    peekOn = true;
    if (peekEl?.seeking) peekNext = peekT;
    else if (peekEl) peekEl.currentTime = peekT;
  }
  function peekLoaded() {
    if (peekEl && peekT !== null) peekEl.currentTime = peekT;
  }
  function peeked() {
    if (peekEl && peekNext !== null) peekEl.currentTime = peekNext;
    peekNext = null;
  }

  // Neighbouring clips along the bottom edge.
  const REEL_SIDE = 3;
  let reel = $derived(list.slice(Math.max(0, index - REEL_SIDE), index + REEL_SIDE + 1));
  let thumbs = $state.raw<Record<string, string>>({});
  const thumbsAsked = new Set<string>();
  $effect(() => {
    for (const { path } of reel) {
      if (thumbsAsked.has(path)) continue;
      thumbsAsked.add(path);
      api
        .thumbnail(path)
        .then((t) => (thumbs = { ...thumbs, [path]: fileUrl(t) }))
        .catch(() => {});
    }
  });

  // The viewer is modal: Tab cycles through its own controls only.
  const FOCUSABLE = 'button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])';
  function trapTab(e: KeyboardEvent) {
    const items = [...panel.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((el) => el.getClientRects().length > 0);
    const at = document.activeElement;
    const inside = !!at && at !== panel && panel.contains(at);
    const edge = e.shiftKey ? items[0] : items[items.length - 1];
    if (inside && at !== edge) return;
    e.preventDefault();
    (e.shiftKey ? items[items.length - 1] : items[0])?.focus();
  }

  /** Space belongs to a focused text field or slider; everywhere else it
   *  plays and pauses. Never to a button: after a mouse click focus stays on
   *  it (WebView2 may even treat that focus as keyboard focus), and Space
   *  would click it again — on "Delete? Sure" that deletes the clip. Buttons
   *  still work with Enter. The seek bar leaves its keys to the viewer too. */
  function onControl() {
    const at = document.activeElement;
    return !!at && at !== panel && at.matches('input, select, textarea, [role="slider"]:not(.seek)');
  }

  function onkey(e: KeyboardEvent) {
    if (closing) return;
    wake();
    if (e.key === 'Tab') return trapTab(e);
    // Already handled by the focused control (a trim handle, a lane).
    if (renaming || e.defaultPrevented) return;
    if (e.key === 'Escape') full ? setFull(false) : close();
    else if (e.key === 'ArrowLeft' && (!isVideo || e.ctrlKey)) go(-1);
    else if (e.key === 'ArrowRight' && (!isVideo || e.ctrlKey)) go(1);
    else if (isVideo && (e.key === 'ArrowLeft' || e.key === 'ArrowRight') && !onControl()) {
      e.preventDefault();
      skip(e.key === 'ArrowLeft' ? -5 : 5);
    } else if (isVideo && e.code === 'Space' && !onControl()) {
      e.preventDefault();
      // Take focus off a mouse-clicked button so the key can't activate it.
      if (document.activeElement instanceof HTMLButtonElement) panel.focus({ preventScroll: true });
      togglePlay();
    } else if (isVideo && e.code === 'KeyI') setIn();
    else if (isVideo && e.code === 'KeyO') setOut();
    else if (!e.ctrlKey && !e.altKey && !e.metaKey && !onControl()) {
      if (isVideo && e.code === 'KeyM') muted = !muted;
      else if (e.code === 'KeyF') setFull(!full);
    }
  }

  /** Shortest selection, in seconds. */
  const MIN_LEN = 0.5;
  const tenth = (t: number) => Math.round(t * 10) / 10;

  function setIn() {
    if (!total) return;
    trimming = true;
    start = Math.min(current, end - MIN_LEN);
  }
  function setOut() {
    if (!total) return;
    trimming = true;
    end = Math.max(current, start + MIN_LEN);
  }

  /** Moves a trim handle (kept inside the clip and apart from the other one)
   *  and shows that frame. */
  function setHandle(which: 'start' | 'end', t: number) {
    if (which === 'start') start = Math.max(0, Math.min(t, end - MIN_LEN));
    else end = Math.min(total, Math.max(t, start + MIN_LEN));
    if (video) video.currentTime = which === 'start' ? start : end;
  }

  // Arrows nudge a handle by 0.1 s (Shift: 1 s), PageUp/PageDown by 10 s,
  // Home/End take it as far as it goes.
  function handleKey(which: 'start' | 'end', e: KeyboardEvent) {
    const at = which === 'start' ? start : end;
    const step = e.shiftKey ? 1 : 0.1;
    const to: Record<string, number> = {
      ArrowLeft: at - step,
      ArrowDown: at - step,
      ArrowRight: at + step,
      ArrowUp: at + step,
      PageDown: at - 10,
      PageUp: at + 10,
      Home: 0,
      End: total,
    };
    if (!(e.key in to)) return;
    e.preventDefault();
    setHandle(which, tenth(to[e.key]));
  }

  function drag(which: 'start' | 'end' | 'seek', e: PointerEvent) {
    if (!track) return;
    const rect = track.getBoundingClientRect();
    const move = (ev: PointerEvent) => {
      const t = Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width)) * total;
      if (which === 'seek') {
        if (video) video.currentTime = t;
      } else setHandle(which, t);
    };
    move(e);
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  }

  // Playback speed; a trim saved below 1× is slowed down the same way.
  // The pitch drops with it, as in the saved file.
  let speed = $state(1);
  function setSpeed(v: number) {
    speed = v;
    if (video) applySpeed(video);
  }
  function applySpeed(el: HTMLMediaElement) {
    el.playbackRate = speed;
    el.preservesPitch = speed === 1;
  }
  const speedLabel = (v: number) => `${new Intl.NumberFormat(app.lang).format(v)}×`;
  const SPEEDS = [1, 0.5, 0.25];
  const nextSpeed = () => setSpeed(SPEEDS[(SPEEDS.indexOf(speed) + 1) % SPEEDS.length]);

  async function trim(replace: boolean) {
    if (busy) return;
    const path = entry.path;
    busy = true;
    try {
      video?.pause();
      const res = await api.trimMedia(path, start, end, replace, trackGains(), speed);
      app.notify(app.t('gallery.trimmed'), 'ok');
      await app.refreshMedia();
      if (!still(path)) return;
      if (replace) close();
      else if (res) onselect(res);
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      busy = false;
    }
  }

  function startRename() {
    newName = entry.name;
    renaming = true;
  }

  // Enter and blur both commit, Esc cancels; whichever comes first ends the
  // editing, so the blur that follows (the field goes away) does nothing.
  async function rename() {
    if (!renaming) return;
    renaming = false;
    const name = newName.trim();
    const path = entry.path;
    if (!name || name === entry.name || busy) return;
    busy = true;
    try {
      const to = await api.renameMedia(path, name);
      await app.refreshMedia();
      if (!still(path)) return;
      const e = app.media.find((m) => m.path === to);
      if (e) onselect(e);
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      busy = false;
    }
  }

  function renameKey(e: KeyboardEvent) {
    if (e.key === 'Enter') rename();
    else if (e.key === 'Escape') {
      // Only the field: the viewer itself stays open.
      e.stopPropagation();
      renaming = false;
    }
  }

  async function del() {
    if (busy) return;
    if (!confirmDelete) {
      confirmDelete = true;
      clearTimeout(confirmTimer);
      confirmTimer = setTimeout(() => (confirmDelete = false), 3000);
      return;
    }
    const path = entry.path;
    const next = list[index + 1] ?? list[index - 1];
    busy = true;
    try {
      await api.deleteMedia(path);
      await app.refreshMedia();
      if (!still(path)) return;
      next ? onselect(next) : close();
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      busy = false;
    }
  }
</script>

<svelte:window onkeydown={onkey} />

<div class="backdrop" in:fade={{ duration: DUR }} out:fade={{ duration: 160 }} onclick={close} role="presentation"></div>
<div class="viewer" class:full class:docked={trimming} class:quiet bind:this={panel} role="dialog" aria-modal="true" aria-label={entry.name} tabindex="-1" onpointermove={wake}>
  <header role="presentation" onpointerenter={() => (overChrome = true)} onpointerleave={() => (overChrome = false)}>
    <div class="title">
      {#if renaming}
        <!-- svelte-ignore a11y_autofocus -->
        <input class="rename" bind:value={newName} autofocus onkeydown={renameKey} onblur={rename} />
      {:else}
        <h3>{entry.name}</h3>
      {/if}
      <div class="meta mono">
        {entry.game ? `${entry.game} · ` : ''}{date(entry.modified, app.lang)} · {bytes(entry.size, app.lang)}{entry.width ? ` · ${entry.width}×${entry.height}` : ''}
      </div>
    </div>
    <div class="actions">
      <button class="btn send" class:done={copied} title={app.t('gallery.sendHint')} onclick={send}>
        {#key copied}
          <span class="send-in" in:rise={{ y: 5, duration: 240 }}>
            {#if copied}<Icon name="check" size={17} stroke={2.2} />{app.t('gallery.copied')}{:else}<Icon name="send" size={17} />{app.t('gallery.send')}{/if}
          </span>
        {/key}
      </button>
      <span class="sep"></span>
      <button
        class="btn ghost icon star"
        class:starred={fav}
        aria-pressed={fav}
        title={app.t(fav ? 'fav.remove' : 'fav.add')}
        onclick={() => app.setFavorite(entry, !fav)}
      >
        <Icon name={fav ? 'starFill' : 'star'} size={18} />
      </button>
      <button class="btn ghost icon" title={app.t('gallery.rename')} disabled={busy} onclick={startRename}><Icon name="rename" size={18} /></button>
      <button class="btn ghost icon" title={app.t('gallery.reveal')} onclick={() => api.revealPath(entry.path)}><Icon name="folder" size={18} /></button>
      <button class="btn ghost icon" title={app.t('gallery.open')} onclick={() => api.openPath(entry.path)}><Icon name="open" size={18} /></button>
      <button class="btn ghost danger" class:icon={!confirmDelete} title={app.t('gallery.delete')} disabled={busy} onclick={del}>
        <Icon name="trash" size={18} />{#if confirmDelete}{app.t('gallery.confirmDelete')}{/if}
      </button>
      <span class="sep"></span>
      <button class="btn ghost icon" title={app.t('gallery.close')} onclick={close}><Icon name="close" size={18} /></button>
    </div>
  </header>

  <div class="stage" bind:this={stageEl}>
    {#if index > 0}
      <button class="nav prev" disabled={busy} onclick={() => go(-1)} aria-label={app.t('gallery.prev')}><Icon name="left" size={20} /></button>
    {/if}
    {#key entry.path}
      {#if isVideo}
        <!-- Read-only (NaN is never written): a two-way binding would start each new <video> where the last clip stopped. -->
        <!-- svelte-ignore a11y_media_has_caption -->
        <video bind:this={video} src={fileUrl(entry.path)} crossorigin="anonymous" autoplay bind:currentTime={() => NaN, (t) => (current = t)} onloadedmetadata={loaded} onloadeddata={loadedData} onerror={onVideoError} onplay={() => (paused = false)} onpause={() => (paused = true)} onclick={togglePlay} ondblclick={() => setFull(!full)}></video>
      {:else}
        <img src={fileUrl(entry.path)} alt={entry.name} />
      {/if}
    {/key}
    {#if playError}
      <div class="playerr">
        <Icon name="alert" size={22} />
        {#if missingCodec}
          {@const codec = missingCodec}
          <p>{app.t(codec === 'hevc' ? 'player.needHevc' : 'player.needAv1')}</p>
          <button class="btn primary" onclick={() => api.openCodecStore(codec)}>{app.t('player.install')}</button>
          <span class="after">{app.t('player.afterInstall')}</span>
          <button class="btn sm ghost" onclick={() => api.openPath(entry.path)}>{app.t('player.openOther')}</button>
        {:else}
          <p>{app.t('player.error')}</p>
          <button class="btn primary" onclick={() => api.openPath(entry.path)}>{app.t('player.openExternal')}</button>
        {/if}
      </div>
    {/if}
    {#if index < list.length - 1}
      <button class="nav next" disabled={busy} onclick={() => go(1)} aria-label={app.t('gallery.next')}><Icon name="right" size={20} /></button>
    {/if}
  </div>

  <div class="bar" role="presentation" onpointerenter={() => (overChrome = true)} onpointerleave={() => (overChrome = false)}>
    {#if isVideo}
      {#if !trimming}
        <div
          class="seek"
          bind:this={seekEl}
          role="slider"
          tabindex="0"
          aria-label={app.t('player.seek')}
          aria-valuemin={0}
          aria-valuemax={tenth(total)}
          aria-valuenow={tenth(current)}
          aria-valuetext={preciseTime(current)}
          onpointerdown={seekDrag}
          onpointermove={peek}
          onpointerleave={() => (peekT = null)}
        >
          <div class="rail"><div class="done" style:width="{total ? (current / total) * 100 : 0}%"></div></div>
          <div class="knob" style:left="{total ? (current / total) * 100 : 0}%"></div>
          {#if peekOn}
            <div class="peek" class:show={peekT !== null} style:left="{peekX}px">
              {#if !peekFailed}
                <!-- svelte-ignore a11y_media_has_caption -->
                <video bind:this={peekEl} src={fileUrl(entry.path)} style:aspect-ratio={aspect()} preload="auto" muted tabindex="-1" aria-hidden="true" onloadedmetadata={peekLoaded} onseeked={peeked} onerror={() => (peekFailed = true)} {@attach unloaded}></video>
              {/if}
              <span class="mono">{preciseTime(peekT ?? 0)}</span>
            </div>
          {/if}
        </div>
      {/if}
      <div class="controls">
        <button class="ctl" title={app.t(paused ? 'player.play' : 'player.pause')} aria-label={app.t(paused ? 'player.play' : 'player.pause')} onclick={togglePlay}><Icon name={paused ? 'play' : 'pause'} size={22} /></button>
        <button class="ctl seconds" title={app.t('player.back5')} aria-label={app.t('player.back5')} onclick={() => skip(-5)}><Icon name="back5" size={20} /></button>
        <button class="ctl seconds" title={app.t('player.forward5')} aria-label={app.t('player.forward5')} onclick={() => skip(5)}><Icon name="forward5" size={20} /></button>
        <span class="clock mono">{preciseTime(current)} <span>/ {preciseTime(total)}</span></span>
        <button class="ctl" title={app.t(muted ? 'player.unmute' : 'player.mute')} aria-label={app.t(muted ? 'player.unmute' : 'player.mute')} onclick={() => (muted = !muted)}><Icon name={muted ? 'speakerOff' : 'speaker'} size={20} /></button>
        <!-- Focus goes back after a drag, or Space and the arrows would stay with the slider. -->
        <input class="vol" type="range" min="0" max="1" step="0.01" aria-label={app.t('player.volume')} style:--v="{(muted ? 0 : volume) * 100}%" bind:value={volume} oninput={() => (muted = false)} onpointerup={() => panel.focus({ preventScroll: true })} />
        <span class="grow"></span>
        {#each tracks as t (t.track)}
          {@const lane = lanes.find((l) => l.track === t.track)}
          <button class="ctl" class:on={!lane?.muted} class:wait={tracksOn && !lanes.length} title={t.label} aria-label={t.label} aria-pressed={!lane?.muted} onclick={() => toggleTrack(t.track)}><Icon name={lane?.muted ? t.offIcon : t.icon} size={19} /></button>
        {/each}
        <button class="ctl speed mono" title={app.t('player.speed')} aria-label={app.t('player.speed')} onclick={nextSpeed}>{speedLabel(speed)}</button>
        <button class="ctl" class:on={trimming} disabled={!total} title={app.t('gallery.trim')} aria-label={app.t('gallery.trim')} aria-pressed={trimming} onclick={() => (trimming = !trimming)}><Icon name="trim" size={20} /></button>
        <button class="ctl" title={app.t(full ? 'player.exitFullscreen' : 'player.fullscreen')} aria-label={app.t(full ? 'player.exitFullscreen' : 'player.fullscreen')} onclick={() => setFull(!full)}><Icon name={full ? 'fullscreenExit' : 'fullscreen'} size={20} /></button>
      </div>
    {/if}
    {#if reel.length > 1 && !trimming}
      <div class="reel">
        {#each reel as e (e.path)}
          <button class="frame" class:on={e.path === entry.path} disabled={busy} title={e.name} aria-label={e.name} aria-current={e.path === entry.path} onclick={() => e.path !== entry.path && onselect(e)}>
            {#if thumbs[e.path]}<img src={thumbs[e.path]} alt="" />{/if}
          </button>
        {/each}
      </div>
    {/if}
  </div>

  {#if isVideo && total > 0 && trimming}
    <div class="trim">
      <div class="trim-head">
        <span class="times mono">{preciseTime(start)} – {preciseTime(end)} <span class="len">{preciseTime(end - start)}</span></span>
        <span class="grow"></span>
        <button class="btn sm ghost" onclick={setIn}>{app.t('gallery.setIn')}</button>
        <button class="btn sm ghost" onclick={setOut}>{app.t('gallery.setOut')}</button>
        <button class="btn sm" disabled={busy} onclick={() => trim(true)}>{app.t('gallery.replace')}</button>
        <button class="btn sm primary" disabled={busy} onclick={() => trim(false)}>{app.t('gallery.saveCopy')}</button>
      </div>
      <div class="timeline" in:rise={{ y: 6, duration: 240 }}>
        <div class="heads">
          <div class="lane-head video-head"><Icon name="film" size={16} />{app.t('trim.video')}</div>
          {#if audioPending && !lanes.length}
            <div class="lane-head pending" out:fade={{ duration: 150 }}>
              <Icon name="speaker" size={17} /><span class="name">{app.t('trim.audio')}</span>
              <span class="val mono">{Math.round(audioDone * 100)}%</span>
            </div>
          {/if}
          {#each lanes as l (l.track)}
            <div class="lane-head" in:fade={{ duration: 200 }}>
              <button class="mute" class:off={l.muted} title={app.t(l.muted ? 'trim.unmute' : 'trim.mute')} onclick={() => (l.muted = !l.muted)}>
                <Icon name={l.muted ? l.offIcon : l.icon} size={17} />
              </button>
              <span class="name">{l.label}</span>
              <span class="val mono" class:changed={!l.muted && l.gain !== 1}>{l.muted ? '—' : `${Math.round(l.gain * 100)}%`}</span>
            </div>
          {/each}
        </div>
        <div class="bodies">
        <div class="track" bind:this={track} onpointerdown={(e) => drag('seek', e)} role="presentation">
          <div class="dim" style:left="0" style:width="{(start / total) * 100}%"></div>
          <div class="dim" style:left="{(end / total) * 100}%" style:right="0"></div>
          <div class="sel" style:left="{(start / total) * 100}%" style:width="{((end - start) / total) * 100}%"></div>
          <div
            class="handle in"
            style:left="{(start / total) * 100}%"
            role="slider"
            tabindex="0"
            aria-label={app.t('trim.start')}
            aria-valuemin={0}
            aria-valuemax={tenth(end - MIN_LEN)}
            aria-valuenow={tenth(start)}
            aria-valuetext={preciseTime(start)}
            onpointerdown={(e) => (e.stopPropagation(), drag('start', e))}
            onkeydown={(e) => handleKey('start', e)}
          ></div>
          <div
            class="handle out"
            style:left="{(end / total) * 100}%"
            role="slider"
            tabindex="0"
            aria-label={app.t('trim.end')}
            aria-valuemin={tenth(start + MIN_LEN)}
            aria-valuemax={tenth(total)}
            aria-valuenow={tenth(end)}
            aria-valuetext={preciseTime(end)}
            onpointerdown={(e) => (e.stopPropagation(), drag('end', e))}
            onkeydown={(e) => handleKey('end', e)}
          ></div>
        </div>
        {#if audioPending && !lanes.length}
          <div class="lane pending" out:fade={{ duration: 150 }} role="progressbar" aria-label={app.t('trim.audio')} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(audioDone * 100)}>
            <div class="fill" style:width="{audioDone * 100}%"></div>
          </div>
        {/if}
        {#each lanes as l (l.track)}
          <div
            class="lane"
            in:fade={{ duration: 200 }}
            title={app.t('trim.volumeHint')}
            role="slider"
            tabindex="0"
            aria-label={l.label}
            aria-valuemin={0}
            aria-valuemax={200}
            aria-valuenow={Math.round(l.gain * 100)}
            onpointerdown={(e) => laneDrag(l, e)}
            ondblclick={() => setGain(l, 1)}
            onkeydown={(e) => laneKey(l, e)}
            {@attach wheel(l)}
          >
            <Waveform peaks={peaks[l.track] ?? []} gain={l.gain} muted={l.muted} from={start / total} to={end / total} />
          </div>
        {/each}
        <div class="head" style:left="{(current / total) * 100}%"></div>
        </div>
      </div>
    </div>
  {/if}
</div>

{#if ghostSrc}
  <img class="fly-thumb" bind:this={ghostEl} src={ghostSrc} alt="" />
{/if}

<style>
  /* Not ".ghost": that's the ghost-button class used in the header. */
  .fly-thumb {
    position: fixed;
    z-index: 60;
    object-fit: cover;
    transform-origin: 0 0;
    pointer-events: none;
    will-change: transform;
  }
  .backdrop {
    position: fixed;
    inset: 0;
    background: rgba(8, 8, 10, 0.78);
    z-index: 50;
  }
  .viewer {
    position: fixed;
    inset: 40px 28px 24px 84px;
    z-index: 51;
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--line-2);
    border-radius: var(--r-lg);
    overflow: hidden;
  }
  .viewer.full {
    inset: 0;
    z-index: 70;
    border: 0;
    border-radius: 0;
  }
  .viewer.quiet {
    cursor: none;
  }
  .quiet header,
  .quiet .bar,
  .viewer.quiet .stage .nav {
    opacity: 0;
  }
  /* Focused on open only to take focus into the dialog: no ring. */
  .viewer:focus-visible {
    outline: none;
  }
  header {
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 10px 10px 10px 18px;
    border-bottom: 1px solid var(--line);
    transition: opacity 0.2s;
  }
  /* Over the picture, except while trimming: nothing may hide the frame being cut. */
  .viewer:not(.docked) header {
    position: absolute;
    inset: 0 0 auto;
    z-index: 3;
    padding-bottom: 36px;
    border-bottom: 0;
    background: linear-gradient(rgba(0, 0, 0, 0.76), transparent);
    pointer-events: none;
  }
  .viewer:not(.docked) .title,
  .viewer:not(.docked) .actions {
    pointer-events: auto;
  }
  .viewer:not(.docked) h3 {
    color: #fff;
  }
  .viewer:not(.docked) .meta {
    color: rgba(255, 255, 255, 0.72);
  }
  .viewer:not(.docked) header .btn:not(.danger, .starred, .done) {
    color: #fff;
  }
  .viewer:not(.docked) .send {
    background: rgba(255, 255, 255, 0.14);
    border-color: transparent;
  }
  .viewer:not(.docked) .sep {
    background: rgba(255, 255, 255, 0.28);
  }
  .title {
    flex: 1;
    min-width: 0;
  }
  h3 {
    font-size: 14.5px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .rename {
    width: 100%;
    max-width: 520px;
    height: 28px;
    padding: 0 8px;
    border-radius: var(--r-sm);
    border: 1px solid var(--accent);
    background: var(--bg);
    font-weight: 600;
    user-select: text;
  }
  .meta {
    margin-top: 2px;
    font-size: 11px;
    color: var(--text-3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .actions {
    display: flex;
    align-items: center;
  }
  .send {
    min-width: 132px;
    height: 34px;
  }
  .send-in {
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .send.done {
    border-color: var(--accent);
    color: var(--accent);
  }
  .star.starred {
    color: var(--fav);
  }
  .sep {
    width: 1px;
    height: 20px;
    background: var(--line-2);
    margin: 0 6px;
  }
  /* The built-in player can't decode this file (codec missing on this PC). */
  .playerr {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    padding: 24px;
    text-align: center;
    color: var(--text-2);
    background: rgba(10, 10, 12, 0.85);
  }
  .playerr .after {
    margin-top: -4px;
    font-size: 12px;
    color: var(--text-3);
  }
  .playerr p {
    margin: 0;
    max-width: 420px;
    font-size: 14px;
  }
  .stage {
    position: relative;
    flex: 1;
    min-height: 0;
    background: #0b0b0d;
  }
  /* Absolutely filled, so a 2560×1440 video can never size the layout. */
  .stage video,
  .stage img {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: contain;
    outline: none;
  }
  .bar {
    padding: 8px 14px;
    border-top: 1px solid var(--line);
    transition: opacity 0.2s;
  }
  .viewer:not(.docked) .bar {
    position: absolute;
    inset: auto 0 0;
    z-index: 3;
    padding: 48px 14px 12px;
    border-top: 0;
    background: linear-gradient(transparent, rgba(0, 0, 0, 0.84) 56%);
    pointer-events: none;
  }
  .viewer:not(.docked) .bar > * {
    pointer-events: auto;
  }
  .seek {
    position: relative;
    height: 16px;
    margin-bottom: 4px;
    display: flex;
    align-items: center;
    cursor: pointer;
    touch-action: none;
    outline: none;
  }
  .rail {
    position: relative;
    flex: 1;
    height: 4px;
    border-radius: 2px;
    background: rgba(255, 255, 255, 0.3);
    transition: height var(--dur-fast);
  }
  .seek:hover .rail,
  .seek:focus-visible .rail {
    height: 6px;
  }
  .done {
    position: absolute;
    inset: 0 auto 0 0;
    border-radius: 2px;
    background: var(--accent-grad);
  }
  .knob {
    position: absolute;
    top: 50%;
    width: 13px;
    height: 13px;
    margin: -6.5px 0 0 -6.5px;
    border-radius: 50%;
    background: #fff;
    pointer-events: none;
  }
  .peek {
    position: absolute;
    bottom: 22px;
    width: 180px;
    transform: translateX(-50%);
    border-radius: var(--r-sm);
    border: 1.5px solid rgba(255, 255, 255, 0.78);
    overflow: hidden;
    background: #000;
    pointer-events: none;
    opacity: 0;
    transition: opacity 0.12s;
  }
  .peek.show {
    opacity: 1;
  }
  .peek video {
    display: block;
    width: 100%;
    object-fit: contain;
  }
  .peek span {
    display: block;
    padding: 2px;
    text-align: center;
    font-size: 11.5px;
    color: #fff;
  }
  .controls {
    container-type: inline-size;
    display: flex;
    align-items: center;
    gap: 2px;
  }
  /* A narrow window: first what the keyboard can also do. */
  @container (max-width: 620px) {
    .vol {
      display: none;
    }
  }
  @container (max-width: 520px) {
    .ctl.seconds {
      display: none;
    }
  }
  .ctl {
    flex-shrink: 0;
    width: 34px;
    height: 34px;
    display: grid;
    place-items: center;
    border-radius: var(--r-sm);
    color: rgba(255, 255, 255, 0.9);
    transition:
      color var(--dur-fast),
      background var(--dur-fast),
      opacity var(--dur-fast);
  }
  .ctl:hover {
    color: #fff;
    background: rgba(255, 255, 255, 0.14);
  }
  .ctl.on {
    color: var(--accent);
    background: var(--accent-soft);
  }
  .ctl.wait,
  .ctl:disabled {
    opacity: 0.5;
  }
  .ctl.speed {
    width: auto;
    min-width: 40px;
    margin: 0 4px;
    padding: 0 8px;
    font-size: 12px;
    background: rgba(255, 255, 255, 0.1);
  }
  .clock {
    margin: 0 8px;
    font-size: 12.5px;
    color: #fff;
    white-space: nowrap;
  }
  .clock span {
    color: rgba(255, 255, 255, 0.6);
  }
  .docked .ctl:not(.on) {
    color: var(--text-2);
  }
  .docked .clock {
    color: var(--text);
  }
  .docked .clock span {
    color: var(--text-3);
  }
  .vol {
    width: 72px;
    height: 16px;
    margin: 0 4px 0 2px;
    appearance: none;
    background: transparent;
    cursor: pointer;
  }
  .vol::-webkit-slider-runnable-track {
    height: 3px;
    border-radius: 2px;
    background: linear-gradient(to right, #fff var(--v), rgba(255, 255, 255, 0.3) var(--v));
  }
  .vol::-webkit-slider-thumb {
    appearance: none;
    width: 11px;
    height: 11px;
    margin-top: -4px;
    border-radius: 50%;
    background: #fff;
  }
  .reel {
    display: flex;
    justify-content: center;
    gap: 6px;
    margin-top: 8px;
  }
  .frame {
    position: relative;
    width: 78px;
    aspect-ratio: 16 / 9;
    border-radius: 6px;
    overflow: hidden;
    background: #000;
    opacity: 0.62;
    transition: opacity var(--dur-fast);
  }
  .frame:hover,
  .frame:focus-visible {
    opacity: 1;
  }
  .frame.on {
    opacity: 1;
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .frame img {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .nav {
    position: absolute;
    top: 50%;
    margin-top: -20px;
    width: 40px;
    height: 40px;
    border-radius: var(--r);
    display: grid;
    place-items: center;
    background: rgba(20, 20, 22, 0.85);
    border: 1px solid var(--line-2);
    color: var(--text-2);
    z-index: 4;
    opacity: 0;
    transition: opacity 0.15s;
  }
  .nav:hover {
    color: var(--text);
  }
  .stage:hover .nav,
  .nav:focus-visible {
    opacity: 1;
  }
  .prev {
    left: 12px;
  }
  .next {
    right: 12px;
  }
  .trim {
    padding: 10px 14px 12px;
    border-top: 1px solid var(--line);
  }
  .trim-head {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .times {
    font-size: 12px;
    color: var(--text-2);
  }
  .len {
    color: var(--accent);
    margin-left: 8px;
  }
  .grow {
    flex: 1;
  }
  /* Two stacked columns (names | strips) with matching row heights, so
     the playhead can run through the video strip and every lane. */
  .timeline {
    display: flex;
    gap: 10px;
    margin-top: 10px;
  }
  .heads {
    width: 150px;
    flex-shrink: 0;
  }
  .bodies {
    position: relative;
    flex: 1;
    min-width: 0;
  }
  .heads,
  .bodies {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .lane-head {
    height: 40px;
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    font-size: 12.5px;
    color: var(--text-2);
  }
  .video-head {
    height: 36px;
    padding-left: 6px;
    gap: 10px;
    color: var(--text-3);
  }
  .mute {
    flex-shrink: 0;
    width: 28px;
    height: 28px;
    display: grid;
    place-items: center;
    border-radius: var(--r-sm);
    border: 1px solid var(--line-2);
    background: var(--panel-2);
    color: var(--text-2);
    transition:
      color var(--dur-fast),
      background var(--dur-fast),
      border-color var(--dur-fast);
  }
  .mute:hover {
    color: var(--text);
    border-color: var(--text-3);
  }
  .mute.off {
    background: transparent;
    color: var(--text-3);
  }
  .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .val {
    font-size: 11.5px;
    color: var(--text-3);
    padding-right: 2px;
  }
  .val.changed {
    color: var(--accent);
  }
  .lane {
    position: relative;
    height: 40px;
    border-radius: var(--r-sm);
    background: var(--bg);
    border: 1px solid var(--line-2);
    overflow: hidden;
    cursor: ns-resize;
    outline: none;
    touch-action: none;
  }
  .lane:focus-visible {
    border-color: var(--accent);
  }
  .lane-head.pending {
    color: var(--text-3);
  }
  .lane.pending {
    border-style: dashed;
    cursor: default;
  }
  .lane.pending .fill {
    position: absolute;
    inset: 0 auto 0 0;
    background: color-mix(in srgb, var(--accent) 22%, transparent);
    border-bottom: 2px solid var(--accent);
    transition: width 0.3s linear;
  }
  .track {
    position: relative;
    height: 36px;
    border-radius: var(--r-sm);
    background: repeating-linear-gradient(90deg, transparent 0 7px, #26262c 7px 8px), var(--bg);
    border: 1px solid var(--line-2);
    cursor: pointer;
  }
  .dim {
    position: absolute;
    top: 0;
    bottom: 0;
    background: rgba(0, 0, 0, 0.55);
    pointer-events: none;
  }
  .sel {
    position: absolute;
    top: -1px;
    bottom: -1px;
    border-top: 2px solid var(--accent);
    border-bottom: 2px solid var(--accent);
    pointer-events: none;
  }
  .head {
    position: absolute;
    top: -3px;
    bottom: -3px;
    width: 2px;
    margin-left: -1px;
    background: #fff;
    pointer-events: none;
    z-index: 3;
  }
  .handle {
    position: absolute;
    top: -1px;
    bottom: -1px;
    width: 10px;
    background: var(--accent);
    cursor: ew-resize;
  }
  .handle:focus-visible {
    outline-color: var(--text);
  }
  .handle.in {
    margin-left: -10px;
    border-radius: 3px 0 0 3px;
  }
  .handle.out {
    border-radius: 0 3px 3px 0;
  }
  .handle::after {
    content: '';
    position: absolute;
    left: 4px;
    top: 12px;
    bottom: 12px;
    width: 2px;
    background: var(--accent-ink);
    opacity: 0.6;
  }
</style>
