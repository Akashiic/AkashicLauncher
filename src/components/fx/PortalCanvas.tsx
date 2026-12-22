import { useEffect, useRef, useState } from 'react'
import { motion } from 'framer-motion'
import { motionLevel, useMotionLevel } from '@/lib/motion'
import { useSettings } from '@/store/settings'
import { useLaunch } from '@/store/launch'
import { useFx } from '@/store/fx'
import { useUi } from '@/store/ui'
import type { PortalScene } from '@/scene/PortalScene'

declare global {
  interface Window {
    __portal?: PortalScene
  }
}

/** A ilha só se monta uma vez por abertura do launcher (não quando a cena é recriada). */
let assembled = false

/**
 * Monta a cena 3D. Pausa com a janela na bandeja/minimizada ou o jogo rodando.
 * No Modo Economia (ou com as animações desligadas) mostra um quadro estático da
 * própria cena. `onLost`: a placa de vídeo caiu e a cena precisa ser recriada.
 */
export function PortalCanvas({ onUnavailable, onLost }: { onUnavailable: () => void; onLost: () => void }) {
  const ref = useRef<HTMLCanvasElement>(null)
  const sceneRef = useRef<PortalScene | null>(null)
  const [visible, setVisible] = useState(false)
  const [ready, setReady] = useState(false)
  const eco = useSettings((s) => s.settings.ecoMode)
  const level = useMotionLevel()
  const awake = useFx((s) => s.awake)
  const covered = useUi((s) => s.route !== 'home')
  const gameRunning = useLaunch((s) => s.phase === 'running')

  // criação / destruição
  useEffect(() => {
    let cancelled = false
    let ro: ResizeObserver | undefined
    const canvas = ref.current!
    const nextFrame = () => new Promise<void>((r) => requestAnimationFrame(() => r()))
    // montagem em etapas curtas: a abertura continua animando enquanto a cena prepara
    import('@/scene/PortalScene')
      .then(async ({ PortalScene }) => {
        await nextFrame()
        if (cancelled) return
        const scene = new PortalScene(canvas)
        sceneRef.current = scene
        if (import.meta.env.DEV) window.__portal = scene
        scene.onFirstFrame = () => setVisible(true)
        scene.onLost = onLost
        await nextFrame()
        await scene.warmup()
        if (cancelled) return
        const fit = () => scene.resize(canvas.clientWidth, canvas.clientHeight)
        fit()
        ro = new ResizeObserver(fit)
        ro.observe(canvas)
        setReady(true)
      })
      .catch((e) => {
        if (cancelled) return
        console.warn('[cena] WebGL indisponível, usando fundo simples.', e)
        onUnavailable()
      })
    return () => {
      cancelled = true
      ro?.disconnect()
      sceneRef.current?.dispose()
      sceneRef.current = null
      if (window.__portal) delete window.__portal
    }
  }, [onUnavailable, onLost])

  // mouse → parallax e luz do cursor
  useEffect(() => {
    const move = (e: MouseEvent) => sceneRef.current?.setMouse((e.clientX / window.innerWidth) * 2 - 1, (e.clientY / window.innerHeight) * 2 - 1)
    window.addEventListener('mousemove', move)
    return () => window.removeEventListener('mousemove', move)
  }, [])

  // o portal responde ao JOGAR: acende no hover, carrega com o progresso, pulsa no clique
  const phase = useLaunch((s) => s.phase)
  const progress = useLaunch((s) => s.progress)
  const playHover = useFx((s) => s.playHover)
  const pulse = useFx((s) => s.pulse)
  useEffect(() => {
    const s = sceneRef.current
    if (!s || !ready) return
    const energy =
      phase === 'verifying' || phase === 'downloading' ? 0.5 + progress * 0.7
      : phase === 'launching' ? 1.3 + progress * 0.6
      : phase === 'running' || phase === 'stopping' ? 0.1
      : playHover ? 0.85
      : 0
    s.setEnergy(energy)
    s.setGentle(level === 'soft')
    s.setCovered(covered)
    // ao abrir o jogo, a câmera mergulha no portal junto com o progresso
    s.setDive(phase === 'launching' ? 0.2 + progress * 0.8 : 0)
  }, [phase, progress, playHover, ready, level, covered])
  useEffect(() => {
    if (pulse) sceneRef.current?.pulse()
  }, [pulse])

  // abertura: os blocos esperam no abismo e a ilha se monta quando a cena é revelada
  const revealed = useFx((s) => s.revealed)
  useEffect(() => {
    const s = sceneRef.current
    if (!s || !ready || assembled) return
    if (eco || motionLevel() === 'off') {
      assembled = true
      s.finishAssembly()
    } else if (!revealed) s.holdAssembly()
    else {
      assembled = true
      s.holdAssembly()
      s.assemble()
    }
  }, [ready, revealed, eco])

  // rodar, pausar ou congelar
  useEffect(() => {
    const s = sceneRef.current
    if (!s || !ready) return
    if (eco || level === 'off') {
      s.stop()
      s.finishAssembly()
      s.renderAt(8, true)
      return
    }
    if (!awake) {
      s.stop()
      return
    }
    s.start()
    if (!gameRunning) return
    // deixa a câmera recuar do portal antes de pausar
    const t = window.setTimeout(() => s.stop(), 3200)
    return () => window.clearTimeout(t)
  }, [ready, eco, level, awake, gameRunning])

  return (
    <motion.canvas
      ref={ref}
      initial={{ opacity: 0 }}
      animate={{ opacity: visible ? 1 : 0 }}
      transition={{ duration: 1.8, ease: [0.16, 1, 0.3, 1] }}
      className="absolute inset-0 h-full w-full"
      aria-hidden
    />
  )
}
