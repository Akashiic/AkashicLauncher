import { createElement, useEffect, useState, type ReactNode } from 'react'
import { MotionConfig } from 'framer-motion'
import { useSettings, type MotionPreference } from '@/store/settings'
import { useFx } from '@/store/fx'
import { bridge } from '@/lib/bridge'

// Windows com "Efeitos de animação" desligados (ou "Ajustar para obter um melhor
// desempenho") avisa o navegador com prefers-reduced-motion.
const query = typeof window !== 'undefined' && window.matchMedia ? window.matchMedia('(prefers-reduced-motion: reduce)') : null

/**
 * - full: tudo.
 * - soft: o launcher continua vivo (portal, brasas, transições), sem os movimentos
 *   grandes que incomodam quem pediu menos movimento: mergulho da câmera, parallax,
 *   clarão e a escuridão se abrindo.
 * - off: parado.
 */
export type MotionLevel = 'full' | 'soft' | 'off'

const levelOf = (pref: MotionPreference, reduced: boolean): MotionLevel => (pref === 'auto' ? (reduced ? 'soft' : 'full') : pref)

/** Nível de animação em uso (Configurações → Áudio & Visual → Animações). */
export function useMotionLevel(): MotionLevel {
  const pref = useSettings((s) => s.settings.motion)
  const reduced = useSystemReduced()
  return levelOf(pref, reduced)
}

/** O mesmo, fora do React ou para ler uma vez só. */
export const motionLevel = () => levelOf(useSettings.getState().settings.motion, query?.matches ?? false)

/** O Windows está pedindo menos movimento (independe da opção do launcher). */
export function useSystemReduced() {
  const [reduced, setReduced] = useState(() => query?.matches ?? false)
  useEffect(() => {
    if (!query) return
    const sync = () => setReduced(query.matches)
    query.addEventListener('change', sync)
    return () => query.removeEventListener('change', sync)
  }, [])
  return reduced
}

/** Mantém `awake` em dia: janela na bandeja ou minimizada não anima nada. */
function useAwakeSync() {
  useEffect(() => {
    const { setAwake } = useFx.getState()
    const onPage = () => setAwake(!document.hidden)
    // garantia: se o mouse passa por cima, a janela está na tela
    const onMouse = () => setAwake(true)
    document.addEventListener('visibilitychange', onPage)
    window.addEventListener('mousemove', onMouse)
    const off = bridge.window.onVisible(setAwake)
    return () => {
      document.removeEventListener('visibilitychange', onPage)
      window.removeEventListener('mousemove', onMouse)
      off()
    }
  }, [])
}

/** Aplica o nível no CSS (classes `calm` e `asleep` no <html>) e no framer-motion. */
export function MotionRoot({ children }: { children: ReactNode }) {
  const level = useMotionLevel()
  const awake = useFx((s) => s.awake)
  useAwakeSync()
  useEffect(() => {
    document.documentElement.classList.toggle('calm', level === 'off')
  }, [level])
  useEffect(() => {
    document.documentElement.classList.toggle('asleep', !awake)
  }, [awake])
  return createElement(MotionConfig, { reducedMotion: level === 'off' ? 'always' : 'never' }, children)
}
