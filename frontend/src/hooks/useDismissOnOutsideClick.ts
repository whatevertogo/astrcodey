import { useEffect, useRef, type RefObject } from 'react'

export interface UseDismissOnOutsideClickOptions {
  event?: 'mousedown' | 'pointerdown'
  closeOnEscape?: boolean
}

export function useDismissOnOutsideClick(
  ref: RefObject<HTMLElement | null>,
  open: boolean,
  onDismiss: () => void,
  options?: UseDismissOnOutsideClickOptions
): void {
  const eventName = options?.event ?? 'mousedown'
  const closeOnEscape = options?.closeOnEscape ?? true
  const onDismissRef = useRef(onDismiss)

  useEffect(() => {
    onDismissRef.current = onDismiss
  })

  useEffect(() => {
    if (!open) return

    const handlePointer = (event: MouseEvent | PointerEvent) => {
      if (ref.current?.contains(event.target as Node)) return
      onDismissRef.current()
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        onDismissRef.current()
      }
    }

    document.addEventListener(eventName, handlePointer)
    if (closeOnEscape) {
      document.addEventListener('keydown', handleKeyDown)
    }
    return () => {
      document.removeEventListener(eventName, handlePointer)
      if (closeOnEscape) {
        document.removeEventListener('keydown', handleKeyDown)
      }
    }
  }, [closeOnEscape, eventName, open, ref])
}
