import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { TimeTravel, TimeTravelRequest } from '../api/types'
import { makeTimeTravel } from '../test/factories'
import { renderWithClient, resetAppStore } from '../test/utils'
import { TimeTravelBar } from './TimeTravelBar'

const h = vi.hoisted(() => ({
  state: null as unknown,
  sent: [] as unknown[],
  respond: null as null | ((request: unknown) => Promise<unknown>),
}))

vi.mock('../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/client')>()
  return {
    ...actual,
    call: vi.fn(async (command: string, args?: { request?: unknown }) => {
      if (command === 'time_travel') return h.state
      if (command === 'set_time_travel') {
        h.sent.push(args?.request)
        if (h.respond) return h.respond(args?.request)
        return h.state
      }
      throw new Error(`unexpected ${command}`)
    }),
  }
})

const ZONE = 'America/Chicago'
const BASE = makeTimeTravel()
const PAST = makeTimeTravel({
  live: false,
  at: '2026-08-25T14:00:00Z',
  date: '2026-08-25',
  session: { open: '2026-08-25T13:30:00Z', close: '2026-08-25T20:00:00Z' },
  steps: {
    minus_1d: '2026-08-24T14:00:00Z',
    minus_1h: '2026-08-25T13:30:00Z',
    minus_15m: '2026-08-25T13:45:00Z',
    plus_15m: '2026-08-25T14:15:00Z',
    plus_1h: '2026-08-25T15:00:00Z',
    plus_1d: '2026-08-26T14:00:00Z',
  },
})

/** Renders and waits for the first `time_travel` answer (the bar is inert before it). */
async function setup(state: TimeTravel) {
  h.state = state
  h.sent = []
  h.respond = null
  const view = renderWithClient(<TimeTravelBar zone={ZONE} />)
  await screen.findByRole('button', { name: /Now / })
  return view
}

beforeEach(() => resetAppStore())

describe('TimeTravelBar', () => {
  it('live: forward steps are disabled, back steps work, Live is pressed', async () => {
    const user = userEvent.setup()
    await setup(BASE)
    expect(await screen.findByText(/Mon Aug 31, 2026 · 11:00 AM CDT/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Forward 15 minutes' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Forward one hour' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Forward one day' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Live' })).toHaveAttribute('aria-pressed', 'true')

    await user.click(screen.getByRole('button', { name: 'Back one hour' }))
    expect(h.sent).toEqual([{ step: '-1h' }])
    await user.click(screen.getByRole('button', { name: 'Live' }))
    expect(h.sent).toHaveLength(1)
  })

  it('travelling: amber clock, forward steps enabled, Live goes back', async () => {
    const user = userEvent.setup()
    await setup(PAST)
    const clock = await screen.findByRole('button', { name: /Choose the date and time/ })
    expect(clock).toHaveTextContent('Tue Aug 25, 2026 · 9:00 AM CDT')
    expect(clock.className).toContain('text-warn')
    expect(clock).toHaveAttribute('title', expect.stringContaining('10:00 AM EDT'))
    const live = screen.getByRole('button', { name: 'Live' })
    expect(live).toHaveAttribute('aria-pressed', 'false')
    await user.click(screen.getByRole('button', { name: 'Forward one day' }))
    await user.click(live)
    expect(h.sent).toEqual([{ step: '+1d' }, { live: true }])
  })

  it('unavailable: inert, with the reason reachable', async () => {
    await setup(
      makeTimeTravel({
        available: false,
        reason: 'Past dates need a provider.',
        provider: null,
        steps: { minus_1d: null, minus_1h: null, minus_15m: null, plus_15m: null, plus_1h: null, plus_1d: null },
      }),
    )
    const group = await screen.findByRole('group', { name: 'Time travel' })
    await waitFor(() => expect(group).toHaveAttribute('title', 'Past dates need a provider.'))
    // Written out beside the bar (not only a tooltip), and it is what the
    // group is described by.
    const note = screen.getByText('Option data not available for past times')
    expect(note).toBeVisible()
    expect(note).not.toHaveClass('sr-only')
    expect(note).toHaveAttribute('title', 'Past dates need a provider.')
    expect(note).toHaveTextContent('Past dates need a provider.')
    expect(group).toHaveAttribute('aria-describedby', note.id)
    expect(screen.getByRole('button', { name: 'Back one day' })).toBeDisabled()
    expect(screen.getByRole('button', { name: /Choose the date and time/ })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Live' })).toHaveAttribute('aria-pressed', 'true')
  })

  it('pending: buttons refuse clicks with a spinner until the move answers', async () => {
    const user = userEvent.setup()
    await setup(PAST)
    let release: (value: unknown) => void = () => {}
    h.respond = () => new Promise((resolve) => (release = resolve))
    await user.click(await screen.findByRole('button', { name: 'Back one day' }))
    expect(await screen.findByRole('status', { name: 'Moving in time' })).toBeInTheDocument()
    for (const name of ['Forward one day', 'Back one hour', 'Live']) {
      expect(screen.getByRole('button', { name })).toHaveAttribute('aria-disabled', 'true')
    }
    expect(screen.getByRole('button', { name: /Choose the date and time/ })).toHaveAttribute('aria-disabled', 'true')
    // A click while pending sends nothing and opens nothing.
    await user.click(screen.getByRole('button', { name: 'Forward one day' }))
    await user.click(screen.getByRole('button', { name: /Choose the date and time/ }))
    await user.click(screen.getByRole('button', { name: 'Live' }))
    expect(h.sent).toEqual([{ step: '-1d' }])
    expect(screen.queryByRole('dialog')).toBeNull()
    await act(async () => release(PAST))
    await waitFor(() => expect(screen.queryByRole('status', { name: 'Moving in time' })).toBeNull())
    expect(screen.getByRole('button', { name: 'Forward one day' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Forward one day' })).not.toHaveAttribute('aria-disabled')
  })

  it('keyboard focus stays on a step button through the move, so it can be pressed again', async () => {
    const user = userEvent.setup()
    await setup(PAST)
    let release: (value: unknown) => void = () => {}
    h.respond = () => new Promise((resolve) => (release = resolve))
    const back = await screen.findByRole('button', { name: 'Back 15 minutes' })
    back.focus()
    await user.keyboard('{Enter}')
    await screen.findByRole('status', { name: 'Moving in time' })
    // A browser blurs an element the moment it becomes `disabled`; jsdom
    // does not, so the attribute itself is what this guards.
    expect(back).toBeEnabled()
    expect(back).toHaveFocus()
    await act(async () => release(PAST))
    await waitFor(() => expect(screen.queryByRole('status', { name: 'Moving in time' })).toBeNull())
    expect(back).toHaveFocus()
    h.respond = null
    await user.keyboard('{Enter}')
    expect(h.sent).toEqual([{ step: '-15m' }, { step: '-15m' }])
  })

  it('a refused move says why, inline, and leaves the clock alone', async () => {
    const user = userEvent.setup()
    const { ApiError } = await import('../api/client')
    await setup(PAST)
    h.respond = () =>
      Promise.reject(new ApiError('no data', 422, { status: 422, detail: 'fixture: no history for Aug 24' }))
    await user.click(await screen.findByRole('button', { name: 'Back one day' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('fixture: no history for Aug 24')
    expect(screen.getByRole('button', { name: /Choose the date and time/ })).toHaveTextContent('Aug 25')
  })

  describe('calendar', () => {
    it('disables non-trading, future and pre-history days and picks a date', async () => {
      const user = userEvent.setup()
      await setup(BASE)
      await user.click(await screen.findByRole('button', { name: /Choose the date and time/ }))
      const dialog = await screen.findByRole('dialog')
      expect(within(dialog).getByText('August 2026')).toBeInTheDocument()
      expect(within(dialog).getByRole('button', { name: 'Saturday, August 29, 2026' })).toBeDisabled()
      expect(within(dialog).getByRole('button', { name: 'Monday, August 31, 2026' })).toHaveAttribute('aria-current', 'date')
      expect(within(dialog).getByRole('button', { name: 'Next month' })).toBeDisabled()
      await user.click(within(dialog).getByRole('button', { name: 'Tuesday, August 25, 2026' }))
      expect(h.sent).toEqual([{ date: '2026-08-25' }])
      expect(screen.queryByRole('dialog')).toBeNull()
    })

    it('focus returns to the calendar button after a pick, and stays there while it is pending', async () => {
      const user = userEvent.setup()
      await setup(BASE)
      let release: (value: unknown) => void = () => {}
      h.respond = () => new Promise((resolve) => (release = resolve))
      const button = await screen.findByRole('button', { name: /Choose the date and time/ })
      await user.click(button)
      const dialog = await screen.findByRole('dialog')
      await user.click(within(dialog).getByRole('button', { name: 'Tuesday, August 25, 2026' }))
      await screen.findByRole('status', { name: 'Moving in time' })
      expect(button).toBeEnabled() // see the step-button test: jsdom never blurs
      expect(button).toHaveFocus()
      await act(async () => release(PAST))
      await waitFor(() => expect(screen.queryByRole('status', { name: 'Moving in time' })).toBeNull())
      expect(button).toHaveFocus()
    })

    it('walks months back and stops at the first available date', async () => {
      const user = userEvent.setup()
      await setup(makeTimeTravel({ earliest: '2026-07-15' }))
      await user.click(await screen.findByRole('button', { name: /Choose the date and time/ }))
      const dialog = await screen.findByRole('dialog')
      await user.click(within(dialog).getByRole('button', { name: 'Previous month' }))
      expect(within(dialog).getByText('July 2026')).toBeInTheDocument()
      expect(within(dialog).getByRole('button', { name: 'Previous month' })).toBeDisabled()
      expect(within(dialog).getByRole('button', { name: 'Tuesday, July 14, 2026' })).toBeDisabled()
      expect(within(dialog).getByRole('button', { name: 'Wednesday, July 15, 2026' })).toBeEnabled()
    })

    it('picks a time in the session, sent as New York HH:MM', async () => {
      const user = userEvent.setup()
      await setup(PAST)
      await user.click(await screen.findByRole('button', { name: /Choose the date and time/ }))
      const select = await screen.findByLabelText('Time')
      expect(select).toHaveValue('10:00')
      expect(within(select).getAllByRole('option')).toHaveLength(27)
      await user.selectOptions(select, '11:15')
      expect(h.sent).toEqual([{ date: '2026-08-25', time: '11:15' } satisfies TimeTravelRequest])
    })

    it('Esc closes it and returns focus to the button', async () => {
      const user = userEvent.setup()
      await setup(BASE)
      const button = await screen.findByRole('button', { name: /Choose the date and time/ })
      await user.click(button)
      await screen.findByRole('dialog')
      await user.keyboard('{Escape}')
      expect(screen.queryByRole('dialog')).toBeNull()
      expect(button).toHaveFocus()
    })

    it('an outside click closes it', async () => {
      const user = userEvent.setup()
      await setup(BASE)
      await user.click(await screen.findByRole('button', { name: /Choose the date and time/ }))
      await screen.findByRole('dialog')
      await user.click(document.body)
      expect(screen.queryByRole('dialog')).toBeNull()
    })
  })
})
