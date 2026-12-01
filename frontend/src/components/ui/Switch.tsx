import { cn } from '../../lib/utils'

interface SwitchProps {
  checked: boolean
  onChange: (checked: boolean) => void
  disabled?: boolean
  size?: 'sm' | 'md'
  ariaLabel: string
  className?: string
}

export function Switch({
  checked,
  onChange,
  disabled = false,
  size = 'md',
  ariaLabel,
  className,
}: SwitchProps) {
  const isSmall = size === 'sm'

  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={cn(
        'relative inline-flex shrink-0 cursor-pointer items-center rounded-full transition-colors duration-150 focus-visible:outline-none focus-visible:shadow-focus-accent disabled:cursor-not-allowed disabled:opacity-45',
        isSmall ? 'h-5 w-9 p-0.5' : 'h-6 w-11 p-0.5',
        checked
          ? 'border border-transparent bg-accent'
          : 'border border-border bg-surface-muted',
        className
      )}
    >
      <span
        className={cn(
          'pointer-events-none block rounded-full bg-surface shadow-soft transition-transform duration-150',
          isSmall ? 'h-3.5 w-3.5' : 'h-4.5 w-4.5',
          checked
            ? isSmall
              ? 'translate-x-4'
              : 'translate-x-5'
            : 'translate-x-0'
        )}
      />
    </button>
  )
}
