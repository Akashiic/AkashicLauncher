// Ponte entre a interface e o processo nativo (Tauri/Rust), com fallback para o navegador (localStorage).
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWindow } from '@tauri-apps/api/window'

export interface AkashicBridge {
  /** Rodando no app desktop (Tauri). */
  isDesktop: boolean
  platform: string
  window: {
    minimize(): void
    toggleMaximize(): void
    close(): void
    hide(): void
    show(): void
    /** Informa o processo nativo se o jogo está rodando (menu da bandeja). */
    setGameRunning(running: boolean): void
    /** "Fechar o jogo" clicado no menu da bandeja. */
    onTrayStopGame(cb: () => void): () => void
    onMaximized(cb: (v: boolean) => void): () => void
    /** A janela apareceu ou sumiu (bandeja, minimizada). O WebView2 não avisa isso sozinho. */
    onVisible(cb: (visible: boolean) => void): () => void
  }
  settings: {
    load(): Promise<unknown>
    save(data: unknown): Promise<string>
    path(): Promise<string>
  }
  shell: { openGameDir(): Promise<string>; openExternal(url: string): Promise<void> }
  /** RAM instalada no PC, em GB (null = o sistema não informa). */
  systemRamGb(): Promise<number | null>
  /** Núcleo do jogo em Rust (só no app desktop). */
  game?: GameApi
  /** Atualização do próprio launcher (só no app desktop). */
  updater?: LauncherUpdaterApi
  /** Contas Microsoft (só no app desktop). Os tokens ficam no cofre do Rust. */
  auth?: AuthApi
}

/** Perfil de uma conta Microsoft (sem tokens). */
export interface MsProfile {
  username: string
  uuid: string
  /** skin ativa em data URL (PNG) */
  skin: string | null
}

/** Erro de conta vindo do Rust: código + mensagem pronta para o jogador. */
export interface AuthFailure {
  code: 'not_configured' | 'busy' | 'cancelled' | 'timeout' | 'network' | 'xbox' | 'no_xbox' | 'child' | 'region' | 'not_approved' | 'no_minecraft' | 'relogin' | 'other'
  message: string
}

export interface AuthApi {
  /** O ID do app da Microsoft veio na build? */
  configured(): Promise<boolean>
  /** Abre a página oficial no navegador e conclui o login. */
  login(handlers: { onStep(step: number): void; onBrowser(url: string): void }): Promise<MsProfile>
  cancel(): Promise<void>
  /** Confere/renova a sessão antes de jogar; devolve o perfil atual. */
  refresh(uuid: string): Promise<MsProfile>
  /** Sair: apaga a sessão do cofre. */
  forget(uuid: string): Promise<void>
}

export interface LauncherUpdateInfo {
  version: string
  current: string
  notes: string | null
}

export interface LauncherUpdaterApi {
  check(): Promise<LauncherUpdateInfo | null>
  /** Baixa, instala e reinicia o launcher. */
  install(): Promise<void>
  onProgress(cb: (p: { downloaded: number; total: number | null }) => void): () => void
}

export interface PlayRequest {
  account: { username: string; uuid: string; type: 'offline' | 'microsoft' }
  memoryGb: number
  jvmArgs: string[]
  javaPath: string | null
  pack: { tag: string; url: string; size: number; sha256?: string } | null
  gpuPreference?: 'auto' | 'integrated' | 'dedicated'
  /** desliga os mods que exigem OpenGL 3.3 */
  compatGpu?: boolean
  /** false = não verifica nem repara o modpack */
  verifyPack?: boolean
  /** como a janela do jogo abre */
  resolution?: '1080p' | '720p' | 'fullscreen' | 'borderless'
}

/** Um mod da pasta mods/ do jogo instalado (src-tauri/src/game/modpack.rs). */
export interface InstalledMod {
  file: string
  name: string
  version: string | null
  /** false = desligado pelo modo compatibilidade */
  enabled: boolean
}

/** Placa de vídeo (src-tauri/src/game/gpu.rs). */
export interface GpuInfo {
  name: string
  kind: 'integrated' | 'dedicated' | 'basic' | 'unknown'
  vramMb: number | null
  driverVersion: string | null
  driverDate: string | null
  score: number
  opengl33: boolean
  vendor: 'nvidia' | 'amd' | 'intel' | null
  /** placa antiga: já no último driver e sem OpenGL 3.3 */
  legacy: boolean
  note: string | null
}

export interface GpuReport {
  gpus: GpuInfo[]
  recommended: number | null
  suggestion: 'auto' | 'integrated' | 'dedicated'
  reason: string
  hybrid: boolean
}

/** Retrato do progresso emitido pelo Rust (`launch:progress`). */
export interface NativeProgress {
  phase: 'verifying' | 'downloading' | 'launching'
  stage: string
  filesDone: number
  filesTotal: number
  bytesDone: number
  bytesTotal: number
  progress: number
  speed: number // bytes/s
  current: string
}

/** Plano/resumo de atualização do modpack calculado pelo Rust. */
export interface UpdateSummary {
  mode: 'none' | 'full' | 'delta' | 'repair'
  from: string | null
  to: string
  downloadBytes: number
  added: number
  changed: number
  removed: number
  repaired: number
}

export type PackRef = NonNullable<PlayRequest['pack']>

/** Problema reconhecido num crash (src-tauri/src/game/crash.rs). */
export interface CrashDiagnosis {
  kind: 'gpu_driver' | 'gpu_unsupported' | 'memory' | 'duplicate_mods' | 'missing_mods'
  title: string
  body: string
  steps: string[]
  gpus: string[]
  links: { label: string; url: string }[]
  evidence: string
}

export interface GameEvents {
  'launch:progress': NativeProgress
  'launch:logs': string[]
  'launch:pack-installed': string
  'game:window': null
  'game:exit': { code: number | null; /** fechado pelo launcher (botão ou bandeja) */ stopped: boolean; crashReport: string | null; diagnosis: CrashDiagnosis | null }
  'launch:pack-updated': UpdateSummary
  'launch:notice': { kind: 'info' | 'warning' | 'error' | 'success'; title: string; body?: string }
}

export interface GameApi {
  play(req: PlayRequest): Promise<void>
  cancel(): Promise<void>
  stop(): Promise<boolean>
  /** `damaged`: arquivos com problema que não deu para restaurar agora. */
  verify(pack: PackRef | null): Promise<{ checked: number; repaired: number; damaged: number }>
  /** O que uma atualização vai baixar (lê só o índice do .zip remoto). */
  plan(pack: PackRef): Promise<UpdateSummary>
  installed(): Promise<string | null>
  /** Placas de vídeo do PC e qual usar. */
  gpuInfo(): Promise<GpuReport>
  /** Os mods instalados de verdade na pasta do jogo (lidos dos jars). */
  mods(): Promise<InstalledMod[]>
  on<K extends keyof GameEvents>(event: K, cb: (payload: GameEvents[K]) => void): () => void
}

const LS_KEY = 'akashic.settings.v1'

const browserBridge: AkashicBridge = {
  isDesktop: false,
  platform: 'web',
  window: {
    minimize: () => console.info('[mock] minimize'),
    toggleMaximize: () => {
      if (document.fullscreenElement) document.exitFullscreen()
      else document.documentElement.requestFullscreen?.().catch(() => {})
    },
    close: () => console.info('[mock] close'),
    hide: () => console.info('[mock] hide (tray)'),
    show: () => console.info('[mock] show'),
    setGameRunning: () => {},
    onTrayStopGame: () => () => {},
    onMaximized: () => () => {},
    onVisible: () => () => {}, // no navegador basta o visibilitychange
  },
  settings: {
    load: async () => {
      try {
        const raw = localStorage.getItem(LS_KEY)
        return raw ? JSON.parse(raw) : null
      } catch {
        return null
      }
    },
    save: async (data) => {
      try {
        localStorage.setItem(LS_KEY, JSON.stringify(data))
      } catch {
        /* storage indisponível */
      }
      return `localStorage:${LS_KEY}`
    },
    path: async () => `localStorage:${LS_KEY}`,
  },
  shell: {
    openGameDir: async () => '~/.akashic/.minecraft (mock)',
    openExternal: async (url) => {
      window.open(url, '_blank', 'noopener,noreferrer')
    },
  },
  systemRamGb: async () => null,
}

function tauriBridge(): AkashicBridge {
  const win = getCurrentWindow()
  // esconder uma janela que já perdeu o foco (o jogo abriu) não gera evento nativo: avisa daqui
  const visibleCbs = new Set<(v: boolean) => void>()
  const visible = (v: boolean) => visibleCbs.forEach((cb) => cb(v))
  const fail = (what: string) => (e: unknown) => console.warn(`[nativo] ${what} falhou:`, e)
  return {
    isDesktop: true,
    platform: navigator.userAgent.includes('Windows') ? 'win32' : navigator.userAgent.includes('Mac') ? 'darwin' : 'linux',
    window: {
      minimize: () => void win.minimize().catch(fail('minimizar')),
      toggleMaximize: () => {}, // janela de tamanho fixo
      close: () => void win.close().catch(fail('fechar')),
      hide: () => void win.hide().then(() => visible(false)).catch(fail('esconder')),
      show: () => (visible(true), void Promise.all([win.unminimize(), win.show(), win.setFocus()]).catch(fail('mostrar'))),
      setGameRunning: (running) => void invoke('set_game_running', { running }).catch(fail('bandeja')),
      onTrayStopGame: (cb) => {
        const off = listen('tray:stop-game', () => cb())
        return () => void off.then((f) => f())
      },
      onMaximized: () => () => {},
      onVisible: (cb) => {
        visibleCbs.add(cb)
        const off = listen<boolean>('window:visible', (e) => cb(e.payload))
        return () => {
          visibleCbs.delete(cb)
          void off.then((f) => f())
        }
      },
    },
    settings: {
      load: () => invoke('settings_load'),
      save: (data) => invoke<string>('settings_save', { data }),
      path: () => invoke<string>('settings_path'),
    },
    shell: {
      openGameDir: () => invoke<string>('open_game_dir'),
      openExternal: (url) => invoke<void>('open_external', { url }),
    },
    systemRamGb: async () => {
      const { ramMb } = await invoke<{ ramMb: number | null }>('system_info')
      return ramMb ? Math.round(ramMb / 1024) : null
    },
    game: {
      play: (req) => invoke<void>('game_play', { req }),
      cancel: () => invoke<void>('game_cancel'),
      stop: () => invoke<boolean>('game_stop'),
      verify: (pack) => invoke('game_verify', { pack }),
      plan: (pack) => invoke<UpdateSummary>('game_update_plan', { pack }),
      installed: () => invoke<string | null>('game_installed'),
      gpuInfo: () => invoke<GpuReport>('gpu_info'),
      mods: () => invoke<InstalledMod[]>('game_mods'),
      on: (event, cb) => {
        const off = listen(event, (e) => cb(e.payload as never))
        return () => void off.then((f) => f())
      },
    },
    auth: {
      configured: () => invoke<boolean>('auth_configured'),
      login: async ({ onStep, onBrowser }) => {
        // ouve os eventos antes de começar, para não perder a primeira etapa
        const offStep = await listen<number>('auth:step', (e) => onStep(e.payload))
        const offUrl = await listen<string>('auth:browser', (e) => onBrowser(e.payload))
        try {
          return await invoke<MsProfile>('auth_login')
        } finally {
          offStep()
          offUrl()
        }
      },
      cancel: () => invoke<void>('auth_cancel'),
      refresh: (uuid) => invoke<MsProfile>('auth_refresh', { uuid }),
      forget: (uuid) => invoke<void>('auth_forget', { uuid }),
    },
    updater: {
      check: () => invoke<LauncherUpdateInfo | null>('launcher_check_update'),
      install: () => invoke<void>('launcher_install_update'),
      onProgress: (cb) => {
        const off = listen<{ downloaded: number; total: number | null }>('launcher:update-progress', (e) => cb(e.payload))
        return () => void off.then((f) => f())
      },
    },
  }
}

const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window

export const bridge: AkashicBridge = isTauri ? tauriBridge() : browserBridge
