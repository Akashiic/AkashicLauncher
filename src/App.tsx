import { useEffect, useRef } from 'react'
import { AnimatePresence, motion } from 'framer-motion'
import { Background } from '@/components/fx/Background'
import { CommandColumn } from '@/components/command/CommandColumn'
import { WindowControls } from '@/components/layout/WindowControls'
import { HomeHero } from '@/components/layout/HomeHero'
import { Panel } from '@/components/layout/Panel'
import { LogsModal } from '@/components/layout/LogsModal'
import { CrashHelp } from '@/components/layout/CrashHelp'
import { Toaster } from '@/components/layout/Toaster'
import { AudioUnlock } from '@/components/layout/AudioUnlock'
import { Intro } from '@/components/layout/Intro'
import { LaunchFlash } from '@/components/layout/LaunchFlash'
import { ModpackPage } from '@/pages/ModpackPage'
import { NewsPage } from '@/pages/NewsPage'
import { SettingsPage } from '@/pages/SettingsPage'
import { SkinPage } from '@/pages/SkinPage'
import { useUi } from '@/store/ui'
import { useSettings } from '@/store/settings'
import { useServer } from '@/store/server'
import { useModpack } from '@/store/modpack'
import { useLaunch } from '@/store/launch'
import { audio } from '@/audio/AudioManager'
import { bridge } from '@/lib/bridge'
import { Logo } from '@/components/ui/Logo'
import { revealWindow } from '@/lib/desktop'
import { parseTag } from '@/lib/modpack'
import { cn, EASE } from '@/lib/cn'

const PANELS = {
  news: { label: 'Notícias', Page: NewsPage },
  modpack: { label: 'Modpack', Page: ModpackPage },
  settings: { label: 'Configurações', Page: SettingsPage },
  skin: { label: 'Skin', Page: SkinPage },
} as const

/**
 * Formato "B · Coluna de Comando" em janela fixa 1000×620.
 * No navegador, o app aparece numa moldura do mesmo tamanho, como a janela real.
 */
export default function App() {
  const route = useUi((s) => s.route)
  const hydrated = useSettings((s) => s.hydrated)
  const hydrate = useSettings((s) => s.hydrate)
  const panel = route === 'home' ? null : PANELS[route]
  const tickServer = useServer((s) => s.tick)

  // versões do modpack (releases TEOF- do GitHub): ao abrir e a cada 30 min
  const checkModpack = useModpack((s) => s.check)
  useEffect(() => {
    void checkModpack()
    const id = window.setInterval(() => void checkModpack(), 30 * 60 * 1000)
    return () => window.clearInterval(id)
  }, [checkModpack])

  // ao fechar o jogo (launcher volta da bandeja) procura atualizações automaticamente
  const phase = useLaunch((s) => s.phase)
  const prevPhase = useRef(phase)
  useEffect(() => {
    if ((prevPhase.current === 'running' || prevPhase.current === 'stopping') && phase === 'ready') void checkModpack()
    prevPhase.current = phase
  }, [phase, checkModpack])

  // janela reaparecendo (ex.: aberta pela bandeja): verifica de novo se faz mais de 2 min
  useEffect(() => {
    const onVisible = () => {
      if (document.hidden) return
      if (Date.now() - useModpack.getState().lastChecked > 2 * 60 * 1000) void checkModpack()
    }
    document.addEventListener('visibilitychange', onVisible)
    return () => document.removeEventListener('visibilitychange', onVisible)
  }, [checkModpack])

  // app desktop: a versão instalada de verdade (pasta do jogo) manda sobre a salva
  useEffect(() => {
    if (!hydrated || !bridge.game) return
    bridge.game
      .installed()
      .then((tag) => {
        const v = tag ? (parseTag(tag)?.version ?? null) : null
        if (useSettings.getState().settings.modpackVersion !== v) useSettings.getState().update({ modpackVersion: v })
      })
      .catch((e) => console.warn('[modpack] não deu para ler a versão instalada:', e))
  }, [hydrated])

  // versão instalada mudou: recalcula o que a próxima atualização vai baixar
  const installedVersion = useSettings((s) => s.settings.modpackVersion)
  useEffect(() => {
    if (hydrated) void useModpack.getState().refreshPlan()
  }, [hydrated, installedVersion])

  // "Fechar o jogo" no menu da bandeja
  useEffect(() => bridge.window.onTrayStopGame(() => useLaunch.getState().stop()), [])

  // mock do status do servidor (substituir por um ping real depois)
  useEffect(() => {
    const id = window.setInterval(tickServer, 2800)
    return () => window.clearInterval(id)
  }, [tickServer])

  // a janela nativa nasce oculta: aparece já com a tela de abertura montada
  useEffect(() => revealWindow(), [])

  useEffect(() => {
    void hydrate().then(() => {
      audio.init()
      audio.startBgm(5) // fade-in ao abrir
      audio.startAmbience(6)
    })
  }, [hydrate])

  return (
    <div className={cn('flex h-full w-full items-center justify-center', !bridge.isDesktop && 'bg-shade')}>
      {/* translateZ(0): elementos "fixed" (modais, toasts) ficam presos à janela */}
      <div
        className={cn(
          'relative flex overflow-hidden bg-bg [transform:translateZ(0)]',
          bridge.isDesktop ? 'h-full w-full' : 'h-[620px] w-[1000px] rounded-2xl border border-line shadow-popover',
        )}
      >
        <Background />
        <AnimatePresence mode="wait">
          {!hydrated ? (
            <motion.div key="boot" exit={{ opacity: 0, scale: 1.05, filter: 'blur(10px)' }} transition={{ duration: 0.6, ease: EASE }} className="relative flex flex-1 items-center justify-center">
              <Logo variant="mark" size={84} pulse />
            </motion.div>
          ) : (
            <motion.div key="shell" initial={{ opacity: 0 }} animate={{ opacity: 1 }} transition={{ duration: 0.6 }} className="relative flex min-h-0 flex-1">
              <CommandColumn />
              <main className="relative min-w-0 flex-1">
                <AnimatePresence>
                  {panel ? (
                    <Panel key={route} label={panel.label}>
                      <panel.Page />
                    </Panel>
                  ) : (
                    <HomeHero key="home" />
                  )}
                </AnimatePresence>
              </main>
            </motion.div>
          )}
        </AnimatePresence>
        <LaunchFlash />
        {hydrated && <Intro />}
        <WindowControls />
        <LogsModal />
        <CrashHelp />
        <Toaster />
        <AudioUnlock />
      </div>
    </div>
  )
}
