import { listen } from '@tauri-apps/api/event';
import { api, setMediaBase } from './api';
import { applyAccent } from './accents';
import { isKey, isLang, matchLang, translate, type Lang, type TKey } from './i18n';
import type { EngineEvent, EngineStatus, HotkeyInfo, MediaEntry, Settings, Snapshot, UpdateInfo } from './types';

export interface Notice {
  id: number;
  text: string;
  tone: 'ok' | 'error' | 'info';
}

/** library://changed: the file's new listing, or that it's gone. Neither
 *  (or no payload) means "something changed, list again". */
type LibraryChange = { path: string; entry?: MediaEntry | null; removed?: boolean };

/** `list` without `path` (and `entry`'s own path), plus `entry` placed like
 *  the backend sorts: newest first. */
function upsert(list: MediaEntry[], path: string, entry: MediaEntry | null): MediaEntry[] {
  const out = list.filter((m) => m.path !== path && m.path !== entry?.path);
  if (entry) {
    const i = out.findIndex((m) => m.modified < entry.modified);
    out.splice(i < 0 ? out.length : i, 0, entry);
  }
  return out;
}

/** Texts that name Windows or what only it has, and what Linux says instead. */
const ON_LINUX: Partial<Record<TKey, TKey>> = {
  'set.default': 'linux.default',
  'set.autostart': 'linux.autostart',
  'set.voiceSeparateDevice': 'linux.voiceDevice',
  'set.overlayHint': 'linux.overlayHint',
  'home.waitGameHint': 'linux.waitGameHint',
  'player.openExternal': 'player.openOther',
};

class AppStore {
  snapshot = $state<Snapshot | null>(null);
  status = $state<EngineStatus | null>(null);
  media = $state<MediaEntry[]>([]);
  mediaLoaded = $state(false);
  update = $state<UpdateInfo | null>(null);
  hotkeyErrors = $state<string[]>([]);
  #listedAt = 0;
  /** "Only in games" holds capture until a game shows up. */
  waitingForGame = $state(false);
  /** Whether this PC's built-in player can play HEVC / AV1 clips (Windows
   *  extensions); null until checked. */
  codecPlayback = $state<{ hevc: boolean; av1: boolean } | null>(null);
  /** Codecs the GPU can encode (null until checked). */
  supportedCodecs = $state<string[] | null>(null);
  notices = $state<Notice[]>([]);
  savedPulse = $state(0);
  /** Bumped when a clip finishes saving (drives the button's "Saved" state). */
  clipSavedAt = $state(0);
  /** Paths saved during this session, highlighted briefly in lists. */
  fresh = $state<Record<string, true>>({});
  /** Set by the hidden in-game menu: library changes are skipped until it
   *  refreshes on its next open. */
  mediaPaused = false;

  #systemLang: Lang = 'en';
  #saveTimer: ReturnType<typeof setTimeout> | null = null;
  /** Settings saves in flight. */
  #saving = 0;
  #persistSeq = 0;
  /** Newest settings from the backend that arrived while a local change was
   *  pending; applied once it is saved, so edits made meanwhile survive. */
  #remote: Settings | null = null;
  #mediaSeq = 0;
  #mediaReq: Promise<void> | null = null;
  /** Listings requested and not answered yet. */
  #listing = 0;
  #noticeId = 0;
  /** Favorite requests made per path, so an older answer can't win. */
  #favSeq: Record<string, number> = {};
  /** The star state the newest pending click asked for, per path. */
  #favWant: Record<string, boolean> = {};

  get settings(): Settings | null {
    return this.snapshot?.settings ?? null;
  }

  get lang(): Lang {
    const l = this.snapshot?.settings.language;
    return isLang(l) ? l : this.#systemLang;
  }

  get linux(): boolean {
    return this.snapshot?.platform === 'linux';
  }

  t = (key: TKey, vars?: Record<string, string | number>) => translate(this.lang, (this.linux && ON_LINUX[key]) || key, vars);

  /** The combo an action really answers to, for showing next to buttons:
   *  on Wayland the desktop decides, or the user's own binding we don't know. */
  accel(key: keyof Settings['hotkeys']): string {
    const info = this.snapshot?.hotkeys;
    if (!info || info.mode === 'app') return this.settings?.hotkeys[key] ?? '';
    return info.mode === 'desktop' ? (info.desktop[key] ?? '') : '';
  }

  async init() {
    // Dropping a file on a window would open it in place of the app.
    for (const type of ['dragover', 'drop']) window.addEventListener(type, (e) => e.preventDefault());
    // Registered before the snapshot is taken: this event only fires on a
    // change, so one sent meanwhile is newer than the snapshot's value.
    let waitingEvent = false;
    await listen<boolean>('capture://waiting', (e) => {
      waitingEvent = true;
      this.waitingForGame = e.payload;
    });
    await listen<string[]>('codecs://supported', (e) => (this.supportedCodecs = e.payload));
    await listen<HotkeyInfo>('hotkeys://info', (e) => {
      if (this.snapshot) this.snapshot.hotkeys = e.payload;
    });
    const snap = await api.snapshot();
    setMediaBase(snap.mediaBase);
    this.#systemLang = isLang(snap.lang) ? snap.lang : matchLang(navigator.language);
    this.snapshot = snap;
    this.status = snap.status;
    this.update = snap.update;
    this.hotkeyErrors = snap.hotkeyErrors;
    if (!waitingEvent) this.waitingForGame = snap.waitingForGame;
    this.supportedCodecs ??= snap.supportedCodecs;
    applyAccent(snap.settings.accent);

    await listen<EngineStatus>('engine://status', (e) => (this.status = e.payload));
    await listen<Settings>('settings://changed', (e) => {
      this.#remote = e.payload;
      if (!this.#pending) this.#applyRemote();
      api.hotkeyErrors().then((h) => (this.hotkeyErrors = h));
    });
    await listen<LibraryChange | null>('library://changed', (e) => {
      if (this.mediaPaused) return;
      const c = e.payload;
      if (c?.removed) return this.#patch(c.path, null);
      const path = c?.entry?.path ?? c?.path;
      // A new or rewritten file is highlighted; one only starred or unstarred is not.
      const next = c?.entry;
      const same = !!next && this.media.some((m) => m.path === next.path && m.modified === next.modified && m.size === next.size);
      if (path && !same) {
        this.fresh[path] = true;
        setTimeout(() => delete this.fresh[path], 2200);
      }
      // An event from an older star click must not undo a newer one.
      const want = path ? this.#favWant[path] : undefined;
      if (c?.entry) this.#patch(c.path, want === undefined ? c.entry : { ...c.entry, favorite: want });
      else this.refreshMedia();
    });
    await listen<UpdateInfo>('update://available', (e) => (this.update = e.payload));
    await listen<EngineEvent>('engine://event', (e) => {
      const ev = e.payload;
      if (ev.type === 'status') {
        const { type: _, ...status } = ev;
        this.status = status;
      }
      if (ev.type === 'clipSaved') this.clipSavedAt = Date.now();
      if (ev.type === 'clipFailed' || ev.type === 'recordingFailed' || ev.type === 'screenshotFailed') {
        this.notify(ev.error, 'error');
      }
    });
    this.refreshMedia();
  }

  /** Main window: files deleted or added in Explorer show up when it is back
   *  in front (unless it was listed a moment ago anyway). */
  watchFocus() {
    const onFocus = () => {
      if (!this.mediaPaused && Date.now() - this.#listedAt > 5000) this.refreshMedia();
    };
    window.addEventListener('focus', onFocus);
    return () => window.removeEventListener('focus', onFocus);
  }

  /** Resolves once the newest listing is in: responses can arrive out of
   *  order, and an older one must not overwrite a newer one. */
  refreshMedia(): Promise<void> {
    this.#listedAt = Date.now();
    const seq = ++this.#mediaSeq;
    this.#listing++;
    const req = api
      .listMedia()
      .finally(() => this.#listing--)
      .then((list) => {
        // A newer request was made meanwhile: wait for that one instead.
        if (seq !== this.#mediaSeq) return this.#mediaReq!;
        // Entries that didn't change keep their objects, so their cards
        // don't render again.
        const old = new Map(this.media.map((m) => [m.path, m]));
        this.media = list.map((m) => {
          const o = old.get(m.path);
          return o && o.modified === m.modified && o.size === m.size && o.favorite === m.favorite && o.name === m.name && o.game === m.game && o.duration === m.duration ? o : m;
        });
        this.mediaLoaded = true;
      })
      // A failed listing keeps the current list; callers (after a rename or
      // delete that did work) must not report it as their own failure.
      .catch((e) => {
        console.error('list media', e);
        if (seq === this.#mediaSeq) this.mediaLoaded = true;
      });
    this.#mediaReq = req;
    return req;
  }

  /** One file changed: updated in place, without listing the whole library. */
  #patch(path: string, entry: MediaEntry | null) {
    this.media = upsert(this.media, path, entry);
    // A listing under way may have been taken before this change and would
    // undo it: a newer one replaces it.
    if (this.#listing) this.refreshMedia();
  }

  /** Stars a file or takes the star off: shown at once, then replaced by the
   *  backend's listing (only the newest request's, on quick repeated clicks). */
  async setFavorite(entry: MediaEntry, on: boolean) {
    const path = entry.path;
    const seq = (this.#favSeq[path] = (this.#favSeq[path] ?? 0) + 1);
    this.#favWant[path] = on;
    const current = this.media.find((m) => m.path === path);
    if (current) this.#patch(path, { ...current, favorite: on });
    try {
      const updated = await api.setFavorite(path, on);
      if (this.#favSeq[path] === seq) {
        delete this.#favWant[path];
        this.#patch(path, updated);
      }
    } catch (e) {
      if (this.#favSeq[path] === seq) {
        delete this.#favWant[path];
        const now = this.media.find((m) => m.path === path);
        if (now) this.#patch(path, { ...now, favorite: !on });
      }
      this.notify(String(e), 'error');
    }
  }

  /** Hides the "what's new" card for good. */
  async dismissWhatsNew() {
    if (!this.snapshot) return;
    this.snapshot.whatsNew = null;
    try {
      await api.dismissWhatsNew();
    } catch (e) {
      this.notify(String(e), 'error');
    }
  }

  async refreshSnapshot() {
    const snap = await api.snapshot();
    this.snapshot = snap;
    this.hotkeyErrors = snap.hotkeyErrors;
  }

  /** Applies a change locally right away and persists it (debounced). */
  change(mutate: (s: Settings) => void, delay = 250) {
    if (!this.snapshot) return;
    mutate(this.snapshot.settings);
    applyAccent(this.snapshot.settings.accent);
    if (this.#saveTimer) clearTimeout(this.#saveTimer);
    this.#saveTimer = setTimeout(() => {
      this.#saveTimer = null;
      this.#persist();
    }, delay);
  }

  /** A local change is waiting to be saved or being saved. */
  get #pending() {
    return this.#saveTimer !== null || this.#saving > 0;
  }

  #applyRemote() {
    const s = this.#remote;
    this.#remote = null;
    if (!s || !this.snapshot) return;
    this.snapshot.settings = s;
    applyAccent(s.accent);
  }

  async #persist() {
    if (!this.snapshot) return;
    const seq = ++this.#persistSeq;
    this.#saving++;
    let failed = false;
    try {
      // Whatever arrived before this save is replaced by it.
      this.#remote = null;
      const saved = await api.updateSettings($state.snapshot(this.snapshot.settings));
      if (seq === this.#persistSeq) this.#remote = saved;
      this.hotkeyErrors = await api.hotkeyErrors();
      this.savedPulse++;
    } catch (e) {
      this.notify(String(e), 'error');
      failed = true;
    } finally {
      this.#saving--;
    }
    // A newer edit is on its way and will bring its own result.
    if (this.#pending) return;
    if (failed) {
      this.#remote = null;
      await this.refreshSnapshot();
    } else {
      this.#applyRemote();
    }
  }

  /** Backend errors are stable codes ("err.not-found", maybe followed by
   *  details), shown translated; a code this version doesn't know becomes
   *  err.unknown. Any other text is shown as is. */
  errorText(msg: string): string {
    const code = /^(?:Error:\s*)?(err\.[\w-]+)/.exec(msg.trim())?.[1] ?? friendlyError(msg);
    if (!code) return msg;
    return this.t(isKey(code) ? code : 'err.unknown');
  }

  notify(msg: string, tone: Notice['tone'] = 'info') {
    const text = this.errorText(msg);
    // The code (and any details) stays findable in the console.
    if (text !== msg) console.warn('error:', msg);
    const id = ++this.#noticeId;
    this.notices.push({ id, text, tone });
    setTimeout(() => (this.notices = this.notices.filter((n) => n.id !== id)), 4500);
  }
}

/** The error code for a technical message from the engine, the updater
 *  or the system (kept in English in the log), when there is one. */
function friendlyError(msg: string): string | undefined {
  const m = msg.toLowerCase();
  const has = (...parts: string[]) => parts.some((p) => m.includes(p));
  if (has('replay buffer is empty', 'replay buffer is off', 'nothing was recorded')) return 'err.buffer-empty';
  if (has('disk is too slow', "can't keep up")) return 'err.disk-slow';
  if (has('no space', 'disk full', 'os error 112', 'storagefull')) return 'err.disk-full';
  if (has('avcodec_open2', 'encoder not found', 'no hardware encoder')) return 'err.encoder';
  if (has('capture', 'duplication', 'duplicateoutput', 'video pipeline', 'graphics device')) return 'err.capture';
  if (has('error sending request', 'dns', 'connection', 'github', 'network', 'timed out')) return 'err.network';
  return undefined;
}

export const app = new AppStore();
