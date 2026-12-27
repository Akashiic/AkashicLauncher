import { create } from 'zustand'
import { JVM_PRESETS, RECOMMENDED_PRESET } from '@/lib/jvm'
import { bridge } from '@/lib/bridge'
import { audio, type AudioSettings, type ChannelSettings } from '@/audio/AudioManager'
import { toast } from '@/store/toasts'

/** 'bundled' = Java 21 (Zulu) do launcher (padrão); 'custom' = outro Java 21, no caminho escolhido pelo jogador. */
export type JavaMode = 'bundled' | 'custom'
export type JvmPreset = 'default' | 'fps' | 'low' | 'custom'
export type Resolution = '1080p' | '720p' | 'fullscreen' | 'borderless'
export type LaunchBehavior = 'tray' | 'keep' | 'close'

export type AccountType = 'microsoft' | 'offline'
/** 'auto' = completas, ou suaves quando o Windows está com as animações desligadas. */
export type MotionPreference = 'auto' | 'full' | 'off'
export type GpuPreference = 'auto' | 'integrated' | 'dedicated'

/** Perfil de jogador. Tokens da Microsoft NUNCA ficam aqui (na versão real: cofre do sistema, via Rust). */
export interface Account {
  id: string
  type: AccountType
  username: string
  uuid: string
  addedAt: number
  /** Skin do perfil (PNG em data URL) ou null para a skin padrão. */
  skinDataUrl: string | null
}

export interface Settings {
  version: 1
  memoryGb: number
  javaMode: JavaMode
  javaPath: string
  jvmPreset: JvmPreset
  jvmArgs: string
  resolution: Resolution
  launchBehavior: LaunchBehavior
  audio: AudioSettings
  ecoMode: boolean
  /** Animações do launcher (ver src/lib/motion.ts). */
  motion: MotionPreference
  /** Placa de vídeo do jogo (preferência de gráficos do Windows para o Java do jogo). */
  gpuPreference: GpuPreference
  /** Modo compatibilidade: desliga os mods que exigem OpenGL 3.3 (Angelica, Mirai). */
  compatGpu: boolean
  /** Verificar e reparar o modpack ao jogar (desligado: abre com os arquivos como estão, para testes). */
  verifyPack: boolean
  /** Perfis de jogador (obrigatório ter ao menos um para jogar). */
  accounts: Account[]
  activeAccountId: string | null
  /** Versão do modpack instalada (ex.: "5.3"), ou null se ainda não instalado. */
  modpackVersion: string | null
}

export { JVM_PRESETS } from '@/lib/jvm'


const ch = (volume: number): ChannelSettings => ({ volume, muted: false })

export const DEFAULT_SETTINGS: Settings = {
  version: 1,
  memoryGb: 6,
  javaMode: 'bundled',
  javaPath: '',
  jvmPreset: RECOMMENDED_PRESET,
  jvmArgs: JVM_PRESETS[RECOMMENDED_PRESET].args,
  resolution: '1080p',
  launchBehavior: 'tray',
  audio: { master: ch(0.8), bgm: ch(0.45), sfx: ch(0.7), sbfx: ch(0.5) },
  ecoMode: false,
  motion: 'auto',
  gpuPreference: 'auto',
  compatGpu: false,
  verifyPack: true,
  accounts: [],
  activeAccountId: null,
  modpackVersion: null,
}

type SaveState = 'idle' | 'saving' | 'saved' | 'error'

interface SettingsStore {
  settings: Settings
  hydrated: boolean
  saveState: SaveState
  savedPath: string
  hydrate(): Promise<void>
  /** Grava já o que ainda espera (antes de fechar, esconder ou reiniciar o launcher). */
  flush(): Promise<void>
  update(patch: Partial<Settings>): void
  setAudio(channel: keyof AudioSettings, patch: Partial<ChannelSettings>): void
  reset(): void
  addAccount(a: Omit<Account, 'id' | 'addedAt' | 'skinDataUrl'> & { skinDataUrl?: string | null }): Account
  /** Atualiza nick/skin (ex.: perfil Microsoft renovado). */
  updateAccount(id: string, patch: Partial<Pick<Account, 'username' | 'skinDataUrl'>>): void
  removeAccount(id: string): void
  setActiveAccount(id: string): void
  setAccountSkin(id: string, skinDataUrl: string | null): void
}

const validSkin = (v: unknown) => (typeof v === 'string' && v.startsWith('data:image/png') ? v : null)
const validAccount = (a: unknown): a is Account => {
  const x = a as Partial<Account>
  return !!x && typeof x.id === 'string' && (x.type === 'microsoft' || x.type === 'offline') && typeof x.username === 'string' && typeof x.uuid === 'string'
}

/** Perfil em uso (ou null se ainda não há perfil). */
export const activeAccount = (s: Settings): Account | null => s.accounts.find((a) => a.id === s.activeAccountId) ?? s.accounts[0] ?? null

/** Mescla profunda e defensiva: arquivos antigos/corrompidos não quebram o app. */
function merge(raw: unknown): Settings {
  if (!raw || typeof raw !== 'object') return structuredClone(DEFAULT_SETTINGS)
  const r = raw as Partial<Settings>
  const d = DEFAULT_SETTINGS
  const audioIn = (r.audio ?? {}) as Partial<AudioSettings>
  const chan = (k: keyof AudioSettings): ChannelSettings => ({
    volume: typeof audioIn[k]?.volume === 'number' ? Math.min(1, Math.max(0, audioIn[k]!.volume)) : d.audio[k].volume,
    muted: typeof audioIn[k]?.muted === 'boolean' ? audioIn[k]!.muted : d.audio[k].muted,
  })
  // campos que não existem mais (mods opcionais e minimapa de mentira, perfis antigos) não voltam
  const { optionalMods: _o, minimap: _m, profileId: _p, followSystemMotion, ...rest } = r as Partial<Settings> & Record<string, unknown>
  const oneOf = <T extends string>(v: unknown, options: readonly T[], fallback: T): T => (options.includes(v as T) ? (v as T) : fallback)
  const jvmPreset = oneOf<JvmPreset>(r.jvmPreset, [...(Object.keys(JVM_PRESETS) as JvmPreset[]), 'custom'], typeof r.jvmArgs === 'string' ? 'custom' : d.jvmPreset)
  return {
    ...d,
    ...rest,
    version: 1,
    // inteiro: o Rust recusa "6.5"
    memoryGb: Math.round(Math.min(16, Math.max(2, Number(r.memoryGb) || d.memoryGb))),
    javaPath: typeof r.javaPath === 'string' ? r.javaPath : d.javaPath,
    jvmPreset,
    jvmArgs: typeof r.jvmArgs === 'string' ? r.jvmArgs : d.jvmArgs,
    resolution: oneOf(r.resolution, ['1080p', '720p', 'fullscreen', 'borderless'], d.resolution),
    launchBehavior: oneOf(r.launchBehavior, ['tray', 'keep', 'close'], d.launchBehavior),
    ecoMode: r.ecoMode === true,
    activeAccountId: typeof r.activeAccountId === 'string' ? r.activeAccountId : null,
    // versões antigas usavam 'auto' (detectar Java do sistema): migra para o Zulu incluso
    javaMode: r.javaMode === 'custom' ? 'custom' : 'bundled',
    // presets não editados acompanham as flags atuais; flags personalizadas ficam como estão
    ...(jvmPreset !== 'custom' ? { jvmArgs: JVM_PRESETS[jvmPreset].args } : {}),
    modpackVersion: typeof r.modpackVersion === 'string' && /^\d+(\.\d+)*$/.test(r.modpackVersion) ? r.modpackVersion : null,
    accounts: Array.isArray(r.accounts) ? r.accounts.filter(validAccount).map((a) => ({ ...a, skinDataUrl: validSkin(a.skinDataUrl) })) : [],
    // versões antigas: "Seguir as animações do Windows" desligado = sempre completas
    motion: r.motion === 'auto' || r.motion === 'full' || r.motion === 'off' ? r.motion : followSystemMotion === false ? 'full' : 'auto',
    compatGpu: r.compatGpu === true,
    verifyPack: r.verifyPack !== false,
    gpuPreference: r.gpuPreference === 'integrated' || r.gpuPreference === 'dedicated' ? r.gpuPreference : 'auto',
    audio: { master: chan('master'), bgm: chan('bgm'), sfx: chan('sfx'), sbfx: chan('sbfx') },
  }
}

let saveTimer: number | undefined
let savedFlashTimer: number | undefined
/** Memória padrão neste PC: 6 GB, ou menos se não sobrarem uns 2 GB para o Windows. */
let defaultMemoryGb = DEFAULT_SETTINGS.memoryGb

async function fitMemoryToPc() {
  const ram = await bridge.systemRamGb().catch(() => null)
  if (ram) defaultMemoryGb = Math.min(DEFAULT_SETTINGS.memoryGb, Math.max(2, ram - 2))
}

/** O arquivo existe mas não deu para ler: gravar por cima apagaria os perfis. */
let loadFailed = false

export const useSettings = create<SettingsStore>((set, get) => {
  const save = async () => {
    window.clearTimeout(saveTimer)
    saveTimer = undefined
    try {
      const path = await bridge.settings.save(get().settings)
      if (saveTimer !== undefined) return // já há outra mudança esperando para gravar
      set({ saveState: 'saved', savedPath: path })
      window.clearTimeout(savedFlashTimer)
      savedFlashTimer = window.setTimeout(() => set((s) => (s.saveState === 'saved' ? { saveState: 'idle' } : s)), 1800)
    } catch (e) {
      console.error(e)
      set({ saveState: 'error' })
    }
  }

  const persist = () => {
    // antes de ler o arquivo só existem os padrões: gravar apagaria o que está salvo
    if (!get().hydrated) return
    if (loadFailed) return set({ saveState: 'error' })
    window.clearTimeout(saveTimer)
    set({ saveState: 'saving' })
    saveTimer = window.setTimeout(() => void save(), 350)
  }

  const commit = (settings: Settings) => {
    set({ settings })
    audio.applySettings(settings.audio)
    document.documentElement.classList.toggle('eco', settings.ecoMode)
    persist()
  }

  return {
    settings: DEFAULT_SETTINGS,
    hydrated: false,
    saveState: 'idle',
    savedPath: '',
    async flush() {
      if (saveTimer !== undefined) await save()
    },
    async hydrate() {
      const raw = await bridge.settings.load().catch((e) => {
        console.error('[configurações]', e)
        loadFailed = true
        return null
      })
      await fitMemoryToPc()
      const settings = merge(raw)
      // primeira vez: um PC de 4 GB não pode começar com 6 GB para o jogo
      if (!raw) settings.memoryGb = defaultMemoryGb
      set({ settings, hydrated: true, savedPath: await bridge.settings.path().catch(() => '') })
      if (loadFailed) toast({ kind: 'error', title: 'Não deu para ler suas configurações', body: 'Seus perfis continuam salvos, mas o arquivo está em uso por outro programa. Feche e abra o launcher de novo; até lá nada é gravado.' }, 12000)
      audio.applySettings(settings.audio)
      document.documentElement.classList.toggle('eco', settings.ecoMode)
    },
    update(patch) {
      commit({ ...get().settings, ...patch })
    },
    setAudio(channel, patch) {
      const s = get().settings
      commit({ ...s, audio: { ...s.audio, [channel]: { ...s.audio[channel], ...patch } } })
    },
    reset() {
      // restaurar padrões nunca apaga os perfis nem esquece o modpack instalado
      const { accounts, activeAccountId, modpackVersion } = get().settings
      commit(structuredClone({ ...DEFAULT_SETTINGS, memoryGb: defaultMemoryGb, accounts, activeAccountId, modpackVersion }))
    },
    addAccount(a) {
      const s = get().settings
      const account: Account = { ...a, id: `${a.type}:${a.uuid}`, addedAt: Date.now(), skinDataUrl: validSkin(a.skinDataUrl) }
      const accounts = [...s.accounts.filter((x) => x.id !== account.id), account]
      commit({ ...s, accounts, activeAccountId: account.id })
      return account
    },
    updateAccount(id, patch) {
      const s = get().settings
      const clean = { ...patch, ...('skinDataUrl' in patch ? { skinDataUrl: validSkin(patch.skinDataUrl) } : {}) }
      commit({ ...s, accounts: s.accounts.map((a) => (a.id === id ? { ...a, ...clean } : a)) })
    },
    removeAccount(id) {
      const s = get().settings
      // conta Microsoft: sai de verdade (apaga a sessão do cofre)
      const gone = s.accounts.find((a) => a.id === id)
      if (gone?.type === 'microsoft') void bridge.auth?.forget(gone.uuid).catch((e) => console.warn('[contas] não deu para apagar a sessão:', e))
      const accounts = s.accounts.filter((a) => a.id !== id)
      const activeAccountId = s.activeAccountId === id ? (accounts[0]?.id ?? null) : s.activeAccountId
      commit({ ...s, accounts, activeAccountId })
    },
    setActiveAccount(id) {
      const s = get().settings
      if (s.accounts.some((a) => a.id === id)) commit({ ...s, activeAccountId: id })
    },
    setAccountSkin(id, skinDataUrl) {
      const s = get().settings
      commit({ ...s, accounts: s.accounts.map((a) => (a.id === id ? { ...a, skinDataUrl: validSkin(skinDataUrl) } : a)) })
    },
  }
})

/** Fecha o launcher sem perder a última mudança (a gravação espera 350 ms). */
export async function closeLauncher() {
  await useSettings.getState().flush()
  bridge.window.close()
}
