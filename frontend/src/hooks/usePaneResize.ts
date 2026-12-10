import { useState, useCallback, useRef, useEffect } from 'react'

export interface UsePaneResizeOptions {
  storageKey: string
  side: 'left' | 'right'
  defaultWidth: number
  minWidth: number
  maxWidth: number
  defaultOpen?: boolean
}

export interface UsePaneResize {
  width: number
  isOpen: boolean
  setIsOpen: React.Dispatch<React.SetStateAction<boolean>>
  toggle: () => void
  onResizeStart: (e: React.PointerEvent) => void
  isResizing: boolean
}

export function usePaneResize({
  storageKey,
  side,
  defaultWidth,
  minWidth,
  maxWidth,
  defaultOpen = true,
}: UsePaneResizeOptions): UsePaneResize {
  const [width, setWidth] = useState(() => {
    try {
      const stored = localStorage.getItem(storageKey)
      if (stored) {
        const parsed = Number(stored)
        if (
          Number.isFinite(parsed) &&
          parsed >= minWidth &&
          parsed <= maxWidth
        ) {
          return parsed
        }
      }
    } catch {
      // Ignore storage errors
    }
    return defaultWidth
  })
  const [isOpen, setIsOpen] = useState(defaultOpen)
  const [isResizing, setIsResizing] = useState(false)
  const startXRef = useRef(0)
  const startWidthRef = useRef(0)

  const persistWidth = useCallback(
    (nextWidth: number) => {
      try {
        localStorage.setItem(storageKey, String(nextWidth))
      } catch {
        // Ignore storage errors
      }
    },
    [storageKey]
  )

  useEffect(() => {
    if (!isResizing) return

    const handlePointerMove = (e: PointerEvent) => {
      const rawDelta = e.clientX - startXRef.current
      const delta = side === 'left' ? rawDelta : -rawDelta
      const nextWidth = Math.min(
        maxWidth,
        Math.max(minWidth, startWidthRef.current + delta)
      )
      setWidth(nextWidth)
    }

    const handlePointerUp = () => {
      setIsResizing(false)
      setWidth((current) => {
        persistWidth(current)
        return current
      })
    }

    window.addEventListener('pointermove', handlePointerMove)
    window.addEventListener('pointerup', handlePointerUp)
    return () => {
      window.removeEventListener('pointermove', handlePointerMove)
      window.removeEventListener('pointerup', handlePointerUp)
    }
  }, [isResizing, maxWidth, minWidth, persistWidth, side])

  const onResizeStart = useCallback(
    (e: React.PointerEvent) => {
      e.preventDefault()
      startXRef.current = e.clientX
      startWidthRef.current = width
      setIsResizing(true)
    },
    [width]
  )

  const toggle = useCallback(() => {
    setIsOpen((v) => !v)
  }, [])

  return { width, isOpen, setIsOpen, toggle, onResizeStart, isResizing }
}
