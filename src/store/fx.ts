import { create } from 'zustand'

/**
 * Ponte visual entre a interface e a cena 3D (sem lógica de jogo):
 * hover do JOGAR acende o portal; o clique dispara um pulso de energia.
 */
interface FxStore {
  playHover: boolean
  pulse: number
  /** Abertura animada terminou (dispara as entradas da interface). */
  introDone: boolean
  setIntroDone(v: boolean): void
  /** A abertura começou a revelar a cena (a ilha do portal se monta). */
  revealed: boolean
  /** Janela na tela. Na bandeja ou minimizada as animações dormem. */
  awake: boolean
  setAwake(v: boolean): void
  setPlayHover(v: boolean): void
  firePulse(): void
}

export const useFx = create<FxStore>((set, get) => ({
  playHover: false,
  pulse: 0,
  introDone: false,
  revealed: false,
  awake: true,
  setAwake: (awake) => get().awake !== awake && set({ awake }),
  setIntroDone: (introDone) => set(introDone ? { introDone, revealed: true } : { introDone }),
  setPlayHover: (playHover) => set({ playHover }),
  firePulse: () => set({ pulse: get().pulse + 1 }),
}))
