<script lang="ts">
  import { untrack } from 'svelte';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';
  import { invoke } from '@tauri-apps/api/core';
  import Icon from '$lib/components/Icon.svelte';
  import Row from '$lib/components/Row.svelte';
  import Switch from '$lib/components/Switch.svelte';
  import Segmented from '$lib/components/Segmented.svelte';
  import Select from '$lib/components/Select.svelte';
  import Slider from '$lib/components/Slider.svelte';
  import HotkeyInput from '$lib/components/HotkeyInput.svelte';
  import MicTest from '$lib/components/MicTest.svelte';
  import Logo from '$lib/components/Logo.svelte';
  import { api } from '$lib/api';
  import { detectPlayback } from '$lib/playback';
  import { cascade, rise } from '$lib/motion';
  import { app } from '$lib/app.svelte';
  import { ACCENTS } from '$lib/accents';
  import { LANGS, LOCALES } from '$lib/i18n';
  import { bytes, matchedFps } from '$lib/format';
  import type { FolderTrouble, Estimate, Hotkeys, AutoStatus, AutoGameStatus, PerfAccess } from '$lib/types';
  import type { TKey } from '$lib/i18n';

  let s = $derived(app.settings!);
  let snap = $derived(app.snapshot!);
  let estimate = $state<Estimate | null>(null);
  let estimateSeq = 0;
  let checking = $state(false);
  let active = $state('capture');
  let showSaved = $state(false);
  let scroller: HTMLElement;

  const codecName = (c: string) => ({ h264: 'H.264', hevc: 'HEVC', av1: 'AV1' })[c] ?? c;

  // --- Auto clips: what each game reports is checked while this page is open.
  let autoStatus = $state<AutoStatus | null>(null);
  $effect(() => {
    const check = () =>
      api
        .autoclipStatus()
        .then((r) => (autoStatus = r))
        .catch(() => {});
    check();
    const t = setInterval(check, 3000);
    return () => clearInterval(t);
  });
  const autoGames = [
    { id: 'cs2', name: 'Counter-Strike 2', events: ['kill', 'multikill', 'ace', 'roundWin'] },
    { id: 'dota', name: 'Dota 2', events: ['kill', 'multikill', 'rampage', 'death'] },
  ] as const;
  const eventKey = (game: string, e: string): TKey =>
    game === 'dota' && e === 'kill' ? 'auto.dotaKill' : (`auto.${e}` as TKey);
  function autoHint(on: boolean, st: AutoGameStatus | undefined): string | undefined {
    if (!st) return undefined;
    if (!st.found) return app.t('auto.notFound');
    if (!on) return undefined;
    if (st.failed) return app.t('auto.noAccess');
    return app.t(st.connected ? 'auto.connected' : 'auto.restart');
  }
  function toggleEvent(game: 'cs2' | 'dota', e: string) {
    app.change((x) => {
      const list = game === 'cs2' ? x.autoClips.cs2Events : x.autoClips.dotaEvents;
      const i = list.indexOf(e);
      if (i >= 0) list.splice(i, 1);
      else list.push(e);
    }, 0);
  }
  let launchCopied = $state(false);
  function copyLaunch() {
    navigator.clipboard.writeText('-gamestateintegration').then(() => {
      launchCopied = true;
      setTimeout(() => (launchCopied = false), 1500);
    });
  }

  // --- In-game stats: whether Windows lets this user read frame rates.
  let perfAccess = $state<PerfAccess | null>(null);
  let perfAsking = $state(false);
  $effect(() => {
    if (!s.perfOverlay.enabled) return;
    api
      .perfAccess()
      .then((a) => (perfAccess = a))
      .catch(() => {});
  });
  async function allowFps() {
    perfAsking = true;
    try {
      await api.grantPerfAccess();
      perfAccess = await api.perfAccess();
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      perfAsking = false;
    }
  }
  const perfData = [
    { id: 'fps', key: 'perf.fps' },
    { id: 'gpu', key: 'perf.gpu' },
    { id: 'cpu', key: 'perf.cpu' },
    { id: 'clock', key: 'perf.clock' },
  ] as const;

  const allSections = [
    { id: 'capture', key: 'set.capture' },
    { id: 'audio', key: 'set.audio' },
    { id: 'hotkeys', key: 'set.hotkeys' },
    { id: 'autoclips', key: 'set.autoclips' },
    { id: 'folders', key: 'set.folders' },
    { id: 'overlay', key: 'set.overlay' },
    { id: 'perf', key: 'set.perf' },
    { id: 'appearance', key: 'set.appearance' },
    { id: 'system', key: 'set.system' },
  ] as const;
  // Stats over the game need a window over it, which Wayland doesn't allow.
  const sections = allSections.filter((x) => !(app.linux && x.id === 'perf'));

  $effect(() => {
    const e = s.engine;
    void [e.monitor, e.resolution, e.codec, e.quality, e.fps, e.matchRefresh, e.bitrateKbps, e.mic, e.systemAudio, e.separateTracks, e.diskBuffer, s.replaySeconds];
    // The snapshot reads every setting; only the fields above should re-run this.
    const snap = untrack(() => $state.snapshot(s));
    // A slider sends every step: ask once it rests, and only the newest answer counts.
    const seq = ++estimateSeq;
    const t = setTimeout(() => {
      api
        .estimate(snap)
        .then((r) => seq === estimateSeq && (estimate = r))
        .catch(() => {});
    }, 120);
    return () => clearTimeout(t);
  });

  $effect(() => {
    if (app.savedPulse) {
      showSaved = true;
      const t = setTimeout(() => (showSaved = false), 1400);
      return () => clearTimeout(t);
    }
  });

  $effect(() => {
    const id = location.hash.slice(1);
    if (id) requestAnimationFrame(() => jump(id));
  });

  // While a click scrolls to its section, the sections passed on the way
  // must not light up one after another: the clicked one stays lit.
  let jumping = false;
  let release: ReturnType<typeof setTimeout> | undefined;
  function jump(id: string) {
    active = id;
    const node = document.getElementById(id);
    if (!node || !scroller) return;
    jumping = true;
    clearTimeout(release);
    // `scrollend` ends it; this covers a scroll that had nowhere to go.
    release = setTimeout(() => (jumping = false), 1500);
    scroller.scrollTo({ top: node.offsetTop - scroller.offsetTop, behavior: 'smooth' });
  }
  function onscrollend() {
    const was = jumping;
    jumping = false;
    clearTimeout(release);
    // Cut short (a wheel turn) or not where it was going: light what is shown.
    if (was) onscroll();
  }

  function onscroll() {
    if (jumping) return;
    for (const sec of sections) {
      const node = document.getElementById(sec.id);
      if (node && node.offsetTop - scroller.offsetTop - scroller.scrollTop < 120) active = sec.id;
    }
  }

  async function pickDir(which: 'clipsDir' | 'screenshotsDir') {
    const dir = await openDialog({ directory: true, defaultPath: s[which] });
    if (typeof dir === 'string') app.change((x) => (x[which] = dir), 0);
  }

  // Folders that can't be saved to; asked again after a change, and on
  // coming back from Windows Security.
  let troubles = $state.raw<FolderTrouble[]>([]);
  const checkFolders = () => api.folderTroubles().then((f) => (troubles = f)).catch(() => {});
  $effect(() => {
    s.clipsDir;
    s.screenshotsDir;
    checkFolders();
  });
  const folderWarn = { protected: 'folder.protectedHint', 'read-only': 'err.folder-read-only', missing: 'err.folder-unavailable' } as const;

  // A found update shows up right here (and on Home).
  let updating = $state(false);
  async function installUpdate() {
    updating = true;
    try {
      await api.installUpdate();
    } catch (e) {
      app.notify(String(e), 'error');
      updating = false;
    }
  }

  // A zip with the log for the developer, saved on the Desktop.
  let reporting = $state(false);
  async function makeReport() {
    reporting = true;
    try {
      await api.makeReport();
      app.notify(app.t('set.reportSaved'), 'ok');
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      reporting = false;
    }
  }

  async function checkUpdate() {
    checking = true;
    try {
      const u = await api.checkUpdate();
      if (!u) app.notify(app.t('set.upToDate'), 'ok');
    } catch (e) {
      app.notify(String(e), 'error');
    } finally {
      checking = false;
    }
  }

  // What the built-in player can play (checked once; extensions installed
  // meanwhile show after a restart).
  $effect(() => {
    if (!app.codecPlayback) detectPlayback().then((p) => (app.codecPlayback = p)).catch(() => {});
  });
  const current = $derived(snap.monitors.find((m) => m.id === s.engine.monitor) ?? snap.monitors.find((m) => m.primary));
  // What "Match the monitor's refresh rate" does on the recorded monitor.
  const refreshHint = $derived.by(() => {
    if (s.engine.matchRefresh === false) return app.t('set.matchRefreshOff');
    const hz = current?.refreshHz ?? 0;
    if (!hz) return '';
    const rate = matchedFps(s.engine.fps, hz);
    // 59.94, not 59.9400599...
    const shown = new Intl.NumberFormat(app.lang, { maximumFractionDigits: 2 }).format(hz);
    return rate === s.engine.fps ? app.t('set.matchRefreshSame', { fps: s.engine.fps, hz: shown }) : app.t('set.matchRefreshOn', { fps: s.engine.fps, rate, hz: shown });
  });
  const resOptions = $derived(
    (
      [
        ['native', app.t('set.native')],
        ['p2160', '2160p'],
        ['p1440', '1440p'],
        ['p1080', '1080p'],
        ['p720', '720p'],
      ] as const
    )
      .filter(([v]) => v === 'native' || !current || Number(v.slice(1)) < current.height)
      .map(([value, label]) => ({ value, label })),
  );
  // More than a quarter of the PC's memory for the RAM buffer is a lot.
  let memHeavy = $derived(!!estimate && !s.engine.diskBuffer && snap.ramTotalMb > 0 && estimate.bufferMb > snap.ramTotalMb / 4);
  let micIsBluetooth = $derived(
    !!(s.engine.micDevice ? snap.audioInputs.find((d) => d.id === s.engine.micDevice) : snap.audioInputs.find((d) => d.isDefault))?.bluetooth,
  );
  const MAX_RAM = 1200;
  const MAX_DISK = 3600;
  const minutes = (sec: number) => `${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, '0')}`;
  const memLabel = (mb: number) => bytes(mb * 1048576, app.lang);
  type HkRow = { key: keyof Hotkeys; label: 'hk.saveClip' | 'hk.toggleReplay' | 'hk.screenshot' | 'hk.toggleRecording' | 'hk.saveShort' | 'hk.toggleMenu' | 'hk.togglePerf' };
  const allHkRows: HkRow[] = [
    { key: 'saveClip', label: 'hk.saveClip' },
    { key: 'saveShort', label: 'hk.saveShort' },
    { key: 'toggleReplay', label: 'hk.toggleReplay' },
    { key: 'screenshot', label: 'hk.screenshot' },
    { key: 'toggleRecording', label: 'hk.toggleRecording' },
    { key: 'toggleMenu', label: 'hk.toggleMenu' },
    { key: 'togglePerf', label: 'hk.togglePerf' },
  ];
  const hkRows = allHkRows.filter((r) => !(app.linux && (r.key === 'toggleMenu' || r.key === 'togglePerf')));
  // Linux: the desktop may keep the hotkeys, or the user binds commands.
  const hkMode = $derived(snap.hotkeys?.mode ?? 'app');
  const hkCommands: Partial<Record<keyof Hotkeys, string>> = {
    saveClip: 'geniusclip save-clip',
    saveShort: 'geniusclip save-short',
    toggleReplay: 'geniusclip toggle-replay',
    screenshot: 'geniusclip screenshot',
    toggleRecording: 'geniusclip toggle-recording',
  };
  let copiedCommand = $state<string | null>(null);
  function copyCommand(c: string) {
    navigator.clipboard.writeText(c).then(() => {
      copiedCommand = c;
      setTimeout(() => (copiedCommand = null), 1500);
    });
  }
  const shortOptions = [10, 15, 30, 60];
</script>

<svelte:window onfocus={checkFolders} />
<div class="layout">
  <aside class="subnav">
    {#each sections as sec}
      <button class:active={active === sec.id} onclick={() => jump(sec.id)}>{app.t(sec.key)}</button>
    {/each}
    <div class="saved mono" class:show={showSaved}>{#key app.savedPulse}<Icon name="check" size={14} stroke={2} />{/key}{app.t('set.saved')}</div>
  </aside>

  <div class="scroll" bind:this={scroller} {onscroll} {onscrollend}>
    <section id="capture" in:rise|global={{ delay: cascade(0) }}>
      <h2>{app.t('set.capture')}</h2>
      <div class="panel body">
        <Row label={app.t('set.replayEnabled')} hint={app.t('set.replayEnabledHint')}>
          <Switch checked={s.replayEnabled} onchange={(v) => api.setReplay(v)} />
        </Row>
        <Row label={app.t('set.gamesOnly')} hint={app.t('set.gamesOnlyHint')}>
          <Switch checked={!!s.gamesOnly} onchange={(v) => app.change((x) => (x.gamesOnly = v), 0)} />
        </Row>
        <Row label={app.t('set.length')}>
          <Slider
            value={s.replaySeconds}
            min={60}
            max={s.engine.diskBuffer ? MAX_DISK : MAX_RAM}
            step={30}
            format={minutes}
            width="280px"
            onchange={(v) => app.change((x) => (x.replaySeconds = v), 600)}
          />
        </Row>
        <Row label={app.t('set.skipSaved')} hint={app.t('set.skipSavedHint')}>
          <Switch checked={s.skipSaved} onchange={(v) => app.change((x) => (x.skipSaved = v))} />
        </Row>
        <Row label={app.t('set.diskBuffer')} hint={app.t('set.diskBufferHint')}>
          <Switch
            checked={s.engine.diskBuffer}
            onchange={(v) =>
              app.change((x) => {
                x.engine.diskBuffer = v;
                // Long buffers only fit on disk.
                if (!v) x.replaySeconds = Math.min(x.replaySeconds, MAX_RAM);
              })}
          />
        </Row>
        {#if snap.hasBattery}
          <Row label={app.t('set.pauseOnBattery')} hint={app.t('set.pauseOnBatteryHint')}>
            <Switch checked={s.pauseOnBattery} onchange={(v) => app.change((x) => (x.pauseOnBattery = v), 0)} />
          </Row>
        {/if}
        <p class="restart-note"><Icon name="info" size={14} />{app.t('set.restartNote')}</p>
        <Row label={app.t('set.quality')}>
          <Segmented
            value={s.engine.quality}
            onchange={(v) => app.change((x) => (x.engine.quality = v))}
            options={(['low', 'medium', 'high', 'ultra'] as const).map((q) => ({ value: q, label: app.t(`set.q.${q}`) }))}
          />
        </Row>
        <Row label={app.t('set.resolution')}>
          <Select value={s.engine.resolution} options={resOptions} onchange={(v) => app.change((x) => (x.engine.resolution = v as typeof x.engine.resolution))} />
        </Row>
        <Row label={app.t('set.fps')}>
          <Segmented mono value={s.engine.fps} onchange={(v) => app.change((x) => (x.engine.fps = v))} options={[30, 60, 120, 144].map((f) => ({ value: f, label: String(f) }))} />
        </Row>
        {#if !app.linux}
          <Row label={app.t('set.matchRefresh')} hint={refreshHint}>
            <Switch checked={s.engine.matchRefresh !== false} onchange={(v) => app.change((x) => (x.engine.matchRefresh = v))} />
          </Row>
        {/if}
        <Row
          label={app.t('set.codec')}
          hint={app.status?.codecFallback ? app.t('set.codecFallback', { codec: codecName(app.status.codecFallback) }) : app.t('set.codecHint')}
        >
          <Segmented
            mono
            value={s.engine.codec}
            onchange={(v) => app.change((x) => (x.engine.codec = v))}
            options={(['h264', 'hevc', 'av1'] as const).map((c) => {
              const off = !!app.supportedCodecs && !app.supportedCodecs.includes(c);
              return { value: c, label: codecName(c), disabled: off, title: off ? app.t('set.codecUnsupported') : undefined };
            })}
          />
        </Row>
        {#if !app.linux && (s.engine.codec === 'hevc' || s.engine.codec === 'av1') && app.codecPlayback && !app.codecPlayback[s.engine.codec]}
          {@const codec = s.engine.codec}
          <div class="memwarn">
            <Icon name="alert" size={16} />
            <span>{app.t('set.codecNoPlay', { codec: codecName(codec) })}</span>
            <button class="btn sm" onclick={() => api.openCodecStore(codec)}>{app.t('set.codecInstall')}</button>
          </div>
        {/if}
        {#if snap.monitors.length > 1}
          <Row label={app.t('set.monitor')}>
            <Select
              width="300px"
              value={s.engine.monitor ?? current?.id ?? ''}
              options={snap.monitors.map((m) => ({ value: m.id, label: m.id === 'portal' ? app.t('linux.portal') : `${m.name} · ${m.width}×${m.height}${m.primary ? ` · ${app.t('set.primary')}` : ''}` }))}
              onchange={(v) => app.change((x) => (x.engine.monitor = v))}
            />
          </Row>
        {/if}
        <Row label={app.t('set.cursor')}>
          <Switch checked={s.engine.captureCursor} onchange={(v) => app.change((x) => (x.engine.captureCursor = v))} />
        </Row>
        <Row label={app.t('set.constantFps')} hint={app.t('set.constantFpsHint')}>
          <Switch checked={!!s.engine.constantFps} onchange={(v) => app.change((x) => (x.engine.constantFps = v), 0)} />
        </Row>
        {#if estimate}
          <div class="estimate mono">
            {estimate.width}×{estimate.height} · {estimate.fps ?? s.engine.fps} {app.t('home.fps')} · {app.t(s.engine.diskBuffer ? 'set.estimateDisk' : 'set.estimate', {
              mbps: (estimate.bitrateKbps / 1000).toFixed(0),
              mem: memLabel(estimate.bufferMb),
            })}
          </div>
          {#if memHeavy}
            <div class="memwarn">
              <Icon name="alert" size={16} />
              <span>{app.t('set.memWarn', { mem: memLabel(estimate.bufferMb), total: memLabel(snap.ramTotalMb) })}</span>
              <button class="btn sm" onclick={() => app.change((x) => (x.engine.diskBuffer = true), 0)}>{app.t('set.memWarnFix')}</button>
            </div>
          {/if}
        {/if}
      </div>
    </section>

    <section id="audio" in:rise|global={{ delay: cascade(1) }}>
      <h2>{app.t('set.audio')}</h2>
      <div class="panel body">
        <p class="restart-note"><Icon name="info" size={14} />{app.t('set.restartNoteAudio')}</p>
        <Row label={app.t('set.system_audio')}>
          <Switch checked={s.engine.systemAudio} onchange={(v) => app.change((x) => (x.engine.systemAudio = v))} />
        </Row>
        {#if s.engine.systemAudio}
          <Row label={app.t('set.device')}>
            <Select
              width="300px"
              value={s.engine.systemDevice ?? ''}
              options={[{ value: '', label: app.t('set.default') }, ...snap.audioOutputs.map((d) => ({ value: d.id, label: d.name }))]}
              onchange={(v) => app.change((x) => (x.engine.systemDevice = v || null))}
            />
          </Row>
          <Row label={app.t('set.volume')}>
            <Slider value={Math.round(s.engine.systemVolume * 100)} min={0} max={200} step={5} format={(v) => `${v}%`} onchange={(v) => app.change((x) => (x.engine.systemVolume = v / 100), 600)} />
          </Row>
        {/if}
        <Row label={app.t('set.mic')}>
          <Switch checked={s.engine.mic} onchange={(v) => app.change((x) => (x.engine.mic = v))} />
        </Row>
        {#if s.engine.mic}
          <Row label={app.t('set.device')}>
            <Select
              width="300px"
              value={s.engine.micDevice ?? ''}
              options={[{ value: '', label: app.t('set.default') }, ...snap.audioInputs.map((d) => ({ value: d.id, label: d.name }))]}
              onchange={(v) => app.change((x) => (x.engine.micDevice = v || null))}
            />
          </Row>
          {#if micIsBluetooth}
            <div class="memwarn"><Icon name="alert" size={16} /><span>{app.t('set.btMic')}</span></div>
          {/if}
          <Row label={app.t('set.volume')}>
            <Slider value={Math.round(s.engine.micVolume * 100)} min={0} max={300} step={5} format={(v) => `${v}%`} onchange={(v) => app.change((x) => (x.engine.micVolume = v / 100), 600)} />
          </Row>
          <Row label={app.t('set.noise')} hint={app.status?.noiseUnavailable ? app.t('set.noiseFailed') : app.t('set.noiseHint')}>
            <Switch checked={s.engine.noiseSuppression} onchange={(v) => app.change((x) => (x.engine.noiseSuppression = v), 0)} />
          </Row>
          {#if s.engine.noiseSuppression}
            <Row label={app.t('set.noiseStrength')}>
              <Slider value={s.engine.noiseStrength} min={0} max={100} step={5} format={(v) => `${v}%`} onchange={(v) => app.change((x) => (x.engine.noiseStrength = v), 120)} />
            </Row>
          {/if}
          <MicTest device={s.engine.micDevice} volume={s.engine.micVolume} />
        {/if}
        {#if s.engine.mic && s.engine.systemAudio}
          <Row label={app.t('set.separate')} hint={app.t('set.separateHint')}>
            <Switch checked={s.engine.separateTracks} onchange={(v) => app.change((x) => (x.engine.separateTracks = v))} />
          </Row>
        {/if}
        {#if s.engine.systemAudio}
          <!-- Process loopback always captures the Windows default device. -->
          <Row label={app.t('set.voiceSeparate')} hint={app.t(s.engine.voiceSeparate && s.engine.systemDevice ? 'set.voiceSeparateDevice' : 'set.voiceSeparateHint')}>
            <Switch
              checked={!!s.engine.voiceSeparate && s.engine.separateTracks}
              onchange={(v) =>
                app.change((x) => {
                  x.engine.voiceSeparate = v;
                  if (v) x.engine.separateTracks = true;
                })}
            />
          </Row>
        {/if}
      </div>
    </section>

    <section id="hotkeys" in:rise|global={{ delay: cascade(2) }}>
      <h2>{app.t('set.hotkeys')}</h2>
      <div class="panel body">
        {#if hkMode !== 'app'}
          <p class="restart-note"><Icon name="info" size={14} />{app.t(hkMode === 'desktop' ? 'linux.hkDesktop' : 'linux.hkManual')}</p>
        {/if}
        {#each hkRows as r}
          <Row
            label={app.t(r.label)}
            hint={app.hotkeyErrors.includes(r.key) ? app.t('home.hotkeyConflict') : hkMode === 'app' && r.key === 'saveShort' && !s.hotkeys.saveShort ? app.t('hk.saveShortHint') : ''}
          >
            {#if hkMode === 'desktop'}
              <span class="mono hkset">{app.accel(r.key) || app.t('hk.none')}</span>
            {:else if hkMode === 'manual'}
              {@const command = hkCommands[r.key] ?? ''}
              <span class="mono hkset">{command}</span>
              <button class="btn sm" onclick={() => copyCommand(command)}>{app.t(copiedCommand === command ? 'auto.copied' : 'auto.copy')}</button>
            {:else}
            <HotkeyInput
              value={s.hotkeys[r.key]}
              conflict={app.hotkeyErrors.includes(r.key)}
              taken={(a) => {
                const other = hkRows.find((o) => o.key !== r.key && s.hotkeys[o.key] === a);
                return other ? app.t(other.label) : null;
              }}
              onchange={(v) => app.change((x) => (x.hotkeys[r.key] = v), 0)}
            />
            {/if}
          </Row>
          {#if r.key === 'saveShort' && (s.hotkeys.saveShort || hkMode !== 'app')}
            <Row label={app.t('set.shortLength')}>
              <Segmented
                mono
                value={s.shortSeconds}
                onchange={(v) => app.change((x) => (x.shortSeconds = v))}
                options={shortOptions.map((n) => ({ value: n, label: `${n} ${app.t('set.sec')}` }))}
              />
            </Row>
          {/if}
        {/each}
      </div>
    </section>

    <section id="autoclips" in:rise|global={{ delay: cascade(3) }}>
      <h2>{app.t('set.autoclips')}</h2>
      <div class="panel body">
        <p class="restart-note"><Icon name="info" size={14} />{app.t('auto.hint')}</p>
        {#each autoGames as g (g.id)}
          {@const on = s.autoClips[g.id]}
          {@const events = g.id === 'cs2' ? s.autoClips.cs2Events : s.autoClips.dotaEvents}
          <Row label={g.name} hint={autoHint(on, autoStatus?.[g.id])}>
            <Switch checked={on} onchange={(v) => app.change((x) => (x.autoClips[g.id] = v), 0)} />
          </Row>
          {#if on}
            <div class="chips" role="group" aria-label={g.name}>
              {#each g.events as e}
                <button class="chip" class:on={events.includes(e)} aria-pressed={events.includes(e)} onclick={() => toggleEvent(g.id, e)}>
                  <Icon name="check" size={13} stroke={2.2} />{app.t(eventKey(g.id, e))}
                </button>
              {/each}
            </div>
            {#if g.id === 'dota'}
              <div class="launch">
                <span>{app.t('auto.dotaLaunch')}</span>
                <code class="mono">-gamestateintegration</code>
                <button class="btn sm ghost" onclick={copyLaunch}>{app.t(launchCopied ? 'auto.copied' : 'auto.copy')}</button>
              </div>
            {/if}
          {/if}
        {/each}
      </div>
    </section>

    <section id="folders" in:rise|global={{ delay: cascade(3) }}>
      <h2>{app.t('set.folders')}</h2>
      <div class="panel body">
        {#each [['clipsDir', 'set.clipsDir'], ['screenshotsDir', 'set.shotsDir']] as const as [k, label]}
          <Row label={app.t(label)} hint={s[k]}>
            <button class="btn sm" onclick={() => api.openMediaDir(k === 'screenshotsDir')}>{app.t('set.open')}</button>
            <button class="btn sm" onclick={() => pickDir(k)}>{app.t('set.change')}</button>
          </Row>
          {@const trouble = troubles.find((f) => f.path === s[k])?.trouble}
          {#if trouble}
            <div class="memwarn">
              <Icon name="alert" size={16} />
              <span>{app.t(folderWarn[trouble])}</span>
              {#if trouble === 'protected'}
                <button class="btn sm" onclick={() => api.openFolderProtection()}>{app.t('folder.allow')}</button>
              {/if}
            </div>
          {/if}
        {/each}
        <Row label={app.t('set.sortByGame')}>
          <Switch checked={s.sortByGame} onchange={(v) => app.change((x) => (x.sortByGame = v))} />
        </Row>
      </div>
    </section>

    <section id="overlay" in:rise|global={{ delay: cascade(4) }}>
      <h2>{app.t('set.overlay')}</h2>
      <div class="panel body">
        <Row label={app.t('set.overlayEnabled')} hint={app.linux ? app.t('linux.overlayHint') : ''}>
          <Switch checked={s.overlay.enabled} onchange={(v) => app.change((x) => (x.overlay.enabled = v))} />
        </Row>
        {#if s.overlay.enabled}
          <Row label={app.t(app.linux ? 'set.overlay' : 'set.corner')}>
            <!-- On Linux the desktop shows them, where it shows all others. -->
            <div class="corners" hidden={app.linux}>
              {#each ['top-left', 'top-right', 'bottom-left', 'bottom-right'] as const as c}
                <button class="corner {c}" class:active={s.overlay.corner === c} aria-label={app.t(`set.corner.${c}`)} onclick={() => app.change((x) => (x.overlay.corner = c), 0)}>
                  <span></span>
                </button>
              {/each}
            </div>
            <button class="btn sm" onclick={() => invoke('preview_toast')}>{app.t('set.preview')}</button>
          </Row>
          <Row label={app.t('set.sound')} hint={app.linux ? '' : app.t('set.soundHint')}>
            <Segmented
              value={s.overlay.sound}
              onchange={(v) => app.change((x) => (x.overlay.sound = v), 0)}
              options={[
                { value: 'off' as const, label: app.t('set.soundOff') },
                { value: 'games' as const, label: app.t('set.soundGames') },
                { value: 'always' as const, label: app.t('set.soundAlways') },
              ]}
            />
          </Row>
        {/if}
      </div>
    </section>

    {#if !app.linux}
    <section id="perf" in:rise|global={{ delay: cascade(4) }}>
      <h2>{app.t('set.perf')}</h2>
      <div class="panel body">
        <Row label={app.t('perf.show')} hint={app.t('perf.showHint')}>
          <Switch checked={s.perfOverlay.enabled} onchange={(v) => api.setPerfOverlay(v)} />
        </Row>
        {#if s.perfOverlay.enabled}
          <Row label={app.t('perf.style')}>
            <Segmented
              value={s.perfOverlay.style}
              onchange={(v) => app.change((x) => (x.perfOverlay.style = v), 0)}
              options={[
                { value: 'line' as const, label: app.t('perf.styleLine') },
                { value: 'panel' as const, label: app.t('perf.stylePanel') },
                { value: 'fps' as const, label: app.t('perf.styleFps') },
              ]}
            />
          </Row>
          <Row label={app.t('set.corner')}>
            <div class="corners">
              {#each ['top-left', 'top-right', 'bottom-left', 'bottom-right'] as const as c}
                <button class="corner {c}" class:active={s.perfOverlay.corner === c} aria-label={app.t(`set.corner.${c}`)} onclick={() => app.change((x) => (x.perfOverlay.corner = c), 0)}>
                  <span></span>
                </button>
              {/each}
            </div>
          </Row>
          {#if s.perfOverlay.style !== 'fps'}
            <div class="chips" role="group" aria-label={app.t('set.perf')}>
              {#each perfData as d (d.id)}
                <button class="chip" class:on={s.perfOverlay[d.id]} aria-pressed={s.perfOverlay[d.id]} onclick={() => app.change((x) => (x.perfOverlay[d.id] = !x.perfOverlay[d.id]), 0)}>
                  <Icon name="check" size={13} stroke={2.2} />{app.t(d.key)}
                </button>
              {/each}
            </div>
          {/if}
          {#if (s.perfOverlay.fps || s.perfOverlay.style === 'fps') && perfAccess && perfAccess !== 'granted'}
            <div class="launch">
              {#if perfAccess === 'needed'}
                <span>{app.t('perf.access')}</span>
                <button class="btn sm" disabled={perfAsking} onclick={allowFps}>{app.t('perf.allow')}</button>
              {:else}
                <span>{app.t('perf.signIn')}</span>
              {/if}
            </div>
          {/if}
        {/if}
      </div>
    </section>
    {/if}

    <section id="appearance" in:rise|global={{ delay: cascade(5) }}>
      <h2>{app.t('set.appearance')}</h2>
      <div class="panel body">
        <Row label={app.t('set.accent')}>
          <div class="swatches">
            {#each Object.entries(ACCENTS) as [id, acc]}
              <button
                class="sw"
                class:active={s.accent === id}
                title={app.t(`accent.${id}` as TKey)}
                style:--c={acc.color}
                onclick={() => app.change((x) => (x.accent = id), 0)}
              ></button>
            {/each}
          </div>
        </Row>
        <Row label={app.t('set.language')}>
          <Select
            width="220px"
            value={s.language}
            onchange={(v) => app.change((x) => (x.language = v), 0)}
            options={[{ value: 'auto', label: app.t('set.lang.auto') }, ...LANGS.map((l) => ({ value: l, label: LOCALES[l].name }))]}
          />
        </Row>
      </div>
    </section>

    <section id="system" in:rise|global={{ delay: cascade(6) }}>
      <h2>{app.t('set.system')}</h2>
      <div class="panel body">
        <Row label={app.t('set.autostart')}>
          <Switch checked={s.autostart} onchange={(v) => app.change((x) => (x.autostart = v))} />
        </Row>
        <!-- On Linux the package manager updates the app. -->
        {#if !app.linux}
          <Row label={app.t('set.autoUpdate')}>
            <Switch checked={s.autoUpdate} onchange={(v) => app.change((x) => (x.autoUpdate = v))} />
          </Row>
        {/if}
        <Row label={app.t('set.report')} hint={app.t('set.reportHint')}>
          <!-- Both labels share one cell, so the button keeps its width. -->
          <button class="btn sm report" class:busy={reporting} disabled={reporting} aria-busy={reporting} onclick={makeReport}>
            <span class="lbl" aria-hidden={reporting}>{app.t('set.reportBtn')}</span>
            <span class="lbl" aria-hidden={!reporting}><span class="spin"></span>{app.t('set.reportBusy')}</span>
          </button>
        </Row>
        <div class="about">
          <Logo size={28} />
          <span class="brand">GeniusClip</span>
          <span class="mono faint">{snap.version}</span>
          <span class="grow"></span>
          {#if app.update}
            <span class="upd">{app.t('home.update', { v: app.update.version })}</span>
            <button class="btn primary sm" disabled={updating} onclick={installUpdate}>{app.t('home.updateBtn')}</button>
          {:else if !app.linux}
            <button class="btn sm" disabled={checking} onclick={checkUpdate}>{app.t('set.checkUpdate')}</button>
          {/if}
        </div>
      </div>
    </section>
  </div>
</div>

<style>
  .layout {
    display: flex;
    gap: 36px;
    max-width: 1020px;
    margin: 0 auto;
    height: 100%;
  }
  .subnav {
    width: 150px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    padding-top: 30px;
  }
  .subnav button {
    position: relative;
    height: 32px;
    padding-left: 14px;
    text-align: left;
    font-size: 13.5px;
    color: var(--text-3);
    border-left: 1px solid var(--line-2);
  }
  .subnav button:hover {
    color: var(--text);
  }
  .subnav button.active {
    color: var(--text);
    border-left: 2px solid var(--accent);
    padding-left: 13px;
  }
  .saved {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-top: 16px;
    padding-left: 14px;
    color: var(--accent);
    font-size: 11.5px;
    opacity: 0;
    transition: opacity 0.2s;
  }
  .saved.show {
    opacity: 1;
  }
  .scroll {
    flex: 1;
    min-width: 0;
    height: 100%;
    overflow-y: auto;
    padding: 0 8px 50vh 0;
  }
  section {
    margin-bottom: 26px;
  }
  h2 {
    font-size: 13px;
    font-weight: 600;
    color: var(--text-2);
    margin: 6px 0 8px 2px;
  }
  .body {
    padding: 2px 18px;
  }
  /* Capture restarts with a new, empty replay when these change. */
  .restart-note {
    display: flex;
    align-items: center;
    gap: 7px;
    margin: 0 -18px;
    padding: 9px 18px;
    border-top: 1px solid var(--line);
    font-size: 12px;
    color: var(--text-3);
  }
  .panel.body > .restart-note:first-child {
    border-top: none;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    padding: 2px 0 12px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 28px;
    padding: 0 12px;
    border-radius: 14px;
    border: 1px solid var(--line-2);
    font-size: 12.5px;
    color: var(--text-2);
  }
  /* Filter chips: the check shows only on a picked one. */
  .chip :global(.ic) {
    display: none;
  }
  .chip.on {
    padding-left: 8px;
    border-color: color-mix(in srgb, var(--accent) 60%, transparent);
    background: color-mix(in srgb, var(--accent) 14%, transparent);
    color: var(--text);
  }
  .chip.on :global(.ic) {
    display: block;
    color: var(--accent);
  }
  .launch {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    padding: 0 0 12px;
    font-size: 12px;
    color: var(--text-3);
  }
  .launch code {
    padding: 2px 7px;
    border-radius: 6px;
    background: var(--bg);
    border: 1px solid var(--line-2);
    color: var(--text);
    user-select: all;
  }
  .memwarn {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 0 -18px;
    padding: 10px 18px;
    border-top: 1px solid var(--line);
    font-size: 12.5px;
    color: var(--warn);
    background: color-mix(in srgb, var(--warn) 6%, transparent);
  }
  .memwarn span {
    flex: 1;
  }
  .memwarn :global(.btn) {
    flex-shrink: 0;
  }
  .report {
    display: inline-grid;
  }
  .report .lbl {
    grid-area: 1 / 1;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
  }
  .report .lbl + .lbl,
  .report.busy .lbl:first-child {
    visibility: hidden;
  }
  .report.busy .lbl + .lbl {
    visibility: visible;
  }
  .report.busy:disabled {
    opacity: 0.75;
    cursor: progress;
  }
  .spin {
    width: 12px;
    height: 12px;
    border-radius: 50%;
    border: 1.6px solid currentColor;
    border-right-color: transparent;
  }
  /* Only while collecting: a hidden spinner would still wake the page every frame. */
  .report.busy .spin {
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .upd {
    font-size: 13px;
    color: var(--accent);
  }
  .estimate {
    margin: 0 -18px;
    padding: 10px 18px;
    border-top: 1px solid var(--line);
    font-size: 11.5px;
    color: var(--text-2);
  }
  .hkset {
    font-size: 12.5px;
    color: var(--text-2);
    user-select: text;
  }
  .corners[hidden] {
    display: none;
  }
  .corners {
    display: flex;
    gap: 6px;
  }
  .corner {
    position: relative;
    width: 44px;
    height: 28px;
    border-radius: var(--r-sm);
    background: var(--bg);
    border: 1px solid var(--line-2);
  }
  .corner span {
    position: absolute;
    width: 14px;
    height: 5px;
    border-radius: 1px;
    background: var(--text-3);
  }
  .corner.top-left span {
    top: 4px;
    left: 4px;
  }
  .corner.top-right span {
    top: 4px;
    right: 4px;
  }
  .corner.bottom-left span {
    bottom: 4px;
    left: 4px;
  }
  .corner.bottom-right span {
    bottom: 4px;
    right: 4px;
  }
  .corner.active {
    border-color: var(--accent);
  }
  .corner.active span {
    background: var(--accent);
  }
  .swatches {
    display: flex;
    gap: 8px;
  }
  .sw {
    width: 22px;
    height: 22px;
    border-radius: 50%;
    background: var(--c);
    box-shadow:
      0 0 0 2px var(--panel),
      0 0 0 3px transparent;
  }
  .sw.active {
    box-shadow:
      0 0 0 2px var(--panel),
      0 0 0 3px var(--text);
  }
  .about {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 0 -18px;
    padding: 12px 18px;
    border-top: 1px solid var(--line);
  }
  .brand {
    font-weight: 600;
  }
  .grow {
    flex: 1;
  }
</style>
