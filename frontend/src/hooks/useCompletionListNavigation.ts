import { useEffect, useRef, useState, type RefObject } from 'react'

interface UseCompletionListNavigationOptions<T> {
  visible: boolean
  items: readonly T[]
  onSelect: (item: T) => void
  onClose: () => void
}

interface UseCompletionListNavigationResult {
  panelRef: RefObject<HTMLDivElement | null>
  selectedIndex: number
  setSelectedIndex: (index: number) => void
}

export function useCompletionListNavigation<T>({
  visible,
  items,
  onSelect,
  onClose,
}: UseCompletionListNavigationOptions<T>): UseCompletionListNavigationResult {
  const [selectedIndex, setSelectedIndex] = useState(0)
  const panelRef = useRef<HTMLDivElement>(null)

  const [prevItems, setPrevItems] = useState(items)
  if (prevItems !== items) {
    setPrevItems(items)
    setSelectedIndex(0)
  }

  useEffect(() => {
    if (!visible) return

    const handleKeyDown = (event: KeyboardEvent) => {
      switch (event.key) {
        case 'ArrowDown':
          if (items.length === 0) return
          event.preventDefault()
          event.stopPropagation()
          setSelectedIndex((prev) => (prev + 1) % items.length)
          break
        case 'ArrowUp':
          if (items.length === 0) return
          event.preventDefault()
          event.stopPropagation()
          setSelectedIndex((prev) => (prev - 1 + items.length) % items.length)
          break
        case 'Tab':
        case 'Enter':
          if (items.length === 0) return
          if (!event.shiftKey && !event.isComposing) {
            event.preventDefault()
            event.stopPropagation()
            if (items[selectedIndex]) {
              onSelect(items[selectedIndex])
            }
          }
          break
        case 'Escape':
          event.preventDefault()
          event.stopPropagation()
          onClose()
          break
      }
    }

    window.addEventListener('keydown', handleKeyDown, { capture: true })
    return () =>
      window.removeEventListener('keydown', handleKeyDown, { capture: true })
  }, [visible, items, selectedIndex, onSelect, onClose])

  useEffect(() => {
    if (!visible || !items[selectedIndex]) return
    const target = panelRef.current?.querySelector(
      `[data-index="${selectedIndex}"]`
    )
    target?.scrollIntoView({ block: 'nearest' })
  }, [selectedIndex, visible, items])

  return { panelRef, selectedIndex, setSelectedIndex }
}
