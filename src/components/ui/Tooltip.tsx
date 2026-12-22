import { useState } from 'react'
import { AnimatePresence, motion } from 'framer-motion'
import { cn } from '@/lib/cn'

type Side = 'right' | 'top' | 'bottom' | 'left'

const pos: Record<Side, string> = {
  right: 'left-full top-1/2 ml-3 -translate-y-1/2',
  left: 'right-full top-1/2 mr-3 -translate-y-1/2',
  top: 'bottom-full left-1/2 mb-2 -translate-x-1/2',
  bottom: 'top-full left-1/2 mt-2 -translate-x-1/2',
}
const from: Record<Side, { x?: number; y?: number }> = {
  right: { x: -6 },
  left: { x: 6 },
  top: { y: 4 },
  bottom: { y: -4 },
}

export function Tooltip({ content, side = 'top', children, className, disabled, align = 'center' }: { content: React.ReactNode; side?: Side; children: React.ReactNode; className?: string; disabled?: boolean; /** 'end': encosta na direita do botão (perto da borda da coluna) */ align?: 'center' | 'end' }) {
  const [open, setOpen] = useState(false)
  return (
    <span
      className={cn('relative inline-flex', className)}
      onMouseEnter={() => setOpen(true)}
      onMouseLeave={() => setOpen(false)}
      onFocus={() => setOpen(true)}
      onBlur={() => setOpen(false)}
    >
      {children}
      <AnimatePresence>
        {open && !disabled && (
          // a posição fica no elemento de fora: o framer-motion escreve o próprio
          // transform e apagaria o -translate que centraliza
          <span className={cn('pointer-events-none absolute z-50', align === 'end' && side === 'top' ? 'bottom-full right-0 mb-2' : pos[side])}>
            <motion.span
              role="tooltip"
              initial={{ opacity: 0, scale: 0.92, ...from[side] }}
              animate={{ opacity: 1, scale: 1, x: 0, y: 0 }}
              exit={{ opacity: 0, scale: 0.95, ...from[side] }}
              transition={{ duration: 0.22, ease: [0.16, 1, 0.3, 1] }}
              className="panel-raised block whitespace-nowrap rounded-lg px-2.5 py-1.5 text-xs text-fg"
            >
              {content}
            </motion.span>
          </span>
        )}
      </AnimatePresence>
    </span>
  )
}
