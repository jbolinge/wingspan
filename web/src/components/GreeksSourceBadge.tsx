/** The "Greeks: Theta Data (gamma computed)" chip.
 *
 *  Renders nothing when every displayed greek is computed (and the setting is
 *  off), so the demo and every existing screenshot are unchanged. */

import type { GreeksMode, GreeksSource } from '../api/types'
import { describeGreeksSource } from '../lib/greeksSource'
import { Pill } from './ui'

export function GreeksSourceBadge({
  source,
  mode,
  className = '',
}: {
  source?: GreeksSource | null
  mode?: GreeksMode
  className?: string
}) {
  const note = describeGreeksSource(source, mode)
  if (!note) return null
  return (
    <Pill
      tone={note.tone}
      title={note.title}
      className={`normal-case ${className}`}
    >
      <span data-testid="greeks-source" role="note" aria-label={`${note.label}. ${note.title}`}>
        {note.label}
      </span>
    </Pill>
  )
}
