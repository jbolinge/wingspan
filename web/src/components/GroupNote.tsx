/** The server's note about the active group (American-style options priced as
 *  European), dismissed once per symbol. */

import { useUnderlyings } from '../api/queries'
import { useAppStore } from '../store/appStore'

export function GroupNote() {
  const data = useUnderlyings().data
  const group = useAppStore((s) => s.group)
  const dismissed = useAppStore((s) => s.dismissedNotes)
  const dismiss = useAppStore((s) => s.dismissNote)
  // Only the note of the group on screen: between a switch and the hand-over
  // the two differ.
  if (!data?.note || data.active !== group || dismissed.includes(group)) return null
  return (
    <div
      role="note"
      className="flex shrink-0 items-start gap-2 rounded border border-info/45 bg-info/10 px-2.5 py-1 text-[11px] text-fg"
    >
      <span className="min-w-0 flex-1">{data.note}</span>
      <button
        type="button"
        className="ws-btn px-1.5 py-0 text-[10px] leading-4"
        aria-label={`Dismiss the ${group} note`}
        title="Dismiss"
        onClick={() => dismiss(group)}
      >
        ✕
      </button>
    </div>
  )
}
