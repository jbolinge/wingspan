/** Time travel (0.7.0) against the demo server on :8791: the bar in the tab
 *  row, the step buttons, the calendar, and the book as of the chosen
 *  instant. The demo's present is pinned to 2026-08-31 12:00 New York and its
 *  fixture source doubles as a synthetic history provider, so the dates below
 *  are fixed facts of `fixtures/demo/legs.csv`:
 *
 *   - Sep Put Spread: opened Aug 10, closed Aug 21;
 *   - Oct Strangle:   opened Aug 24 (10:12:35 Chicago);
 *   - Nov Condor and the XSP Hedge: opened Aug 26.
 *
 *  The servers are shared by the whole (serial) suite, and a server left in
 *  the past would break every later spec that expects `DEMO · fixture`, so
 *  every test here goes back to Live in `afterEach`, pass or fail. */

import { expect, type Page, test } from '@playwright/test'
import type { ClosedTradesResponse, MarketSnapshot, TimeTravel, TradesResponse } from '../src/api/types'
import { DEMO_BASE_URL } from '../playwright.config'
import { collectConsoleErrors, DEMO_BOOK_TRADE_IDS, gotoApp, positionsTable, tradeRow, tradeRows } from './helpers'

test.use({ baseURL: DEMO_BASE_URL })

test.afterEach(async ({ request }) => {
  const response = await request.put('/api/v1/time', { data: { live: true } })
  expect(response.ok()).toBe(true)
  expect(((await response.json()) as TimeTravel).live).toBe(true)
})

function bar(page: Page) {
  return page.getByRole('group', { name: 'Time travel' })
}

function calendarButton(page: Page) {
  return bar(page).getByRole('button', { name: /^Choose the date and time/ })
}

/** The SPX level the status bar prints, formatted the way `fmtNumber` does. */
function spxText(last: number): string {
  return last.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

test('at Live the bar is enabled, the backward steps work and every forward step is disabled', async ({
  page,
  request,
}) => {
  const time = (await (await request.get('/api/v1/time')).json()) as TimeTravel
  expect(time).toMatchObject({ available: true, live: true, provider: 'fixture' })
  expect(time.steps).toMatchObject({ plus_15m: null, plus_1h: null, plus_1d: null })

  await gotoApp(page)
  const group = bar(page)
  await expect(group).toBeVisible()
  for (const name of ['Back one day', 'Back one hour', 'Back 15 minutes']) {
    await expect(group.getByRole('button', { name, exact: true })).toBeEnabled()
  }
  for (const name of ['Forward 15 minutes', 'Forward one hour', 'Forward one day']) {
    await expect(group.getByRole('button', { name, exact: true })).toBeDisabled()
  }
  await expect(calendarButton(page)).toBeEnabled()
  await expect(group.getByRole('button', { name: 'Live', exact: true })).toHaveAttribute('aria-pressed', 'true')
})

test('one day back moves the date, the SPX level and the pill to HISTORY', async ({ page, request }) => {
  const consoleErrors = collectConsoleErrors(page)
  await gotoApp(page)
  await expect(page.getByText('7,750.00')).toBeVisible()
  const before = (await calendarButton(page).textContent()) ?? ''
  expect(before).toContain('Aug 31, 2026')

  await bar(page).getByRole('button', { name: 'Back one day', exact: true }).click()

  // Friday Aug 28 (the 29th and 30th are a weekend), same time of day.
  await expect(calendarButton(page)).toContainText('Fri Aug 28, 2026')
  const time = (await (await request.get('/api/v1/time')).json()) as TimeTravel
  expect(time).toMatchObject({ live: false, date: '2026-08-28', at: '2026-08-28T16:00:00Z' })

  const snapshot = (await (await request.get('/api/v1/market/snapshot')).json()) as MarketSnapshot
  expect(snapshot.historical).toBe(true)
  expect(snapshot.as_of).toBe('2026-08-28T16:00:00Z')
  expect(snapshot.spot?.last).not.toBe(7750)
  await expect(page.getByText(spxText(snapshot.spot?.last ?? 0))).toBeVisible()
  await expect(page.getByText('7,750.00')).toHaveCount(0)

  await expect(page.getByRole('banner').getByText('HISTORY · fixture')).toBeVisible()
  await expect(page.getByRole('banner').getByText('DEMO · fixture')).toHaveCount(0)
  // Live is the way back now, and a forward step is possible again.
  const group = bar(page)
  await expect(group.getByRole('button', { name: 'Live', exact: true })).toHaveAttribute('aria-pressed', 'false')
  await expect(group.getByRole('button', { name: 'Forward one day', exact: true })).toBeEnabled()
  expect(consoleErrors).toEqual([])
})

test('Aug 25 from the calendar: only the Oct Strangle is open and the Sep Put Spread is closed', async ({
  page,
  request,
}) => {
  await gotoApp(page, { selected: [...DEMO_BOOK_TRADE_IDS] })
  await expect(tradeRows(page)).toHaveCount(3)

  await calendarButton(page).click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toBeVisible()
  // Weekends are not trading days; the present's future is out of reach.
  await expect(dialog.locator('[data-day="2026-08-29"]')).toBeDisabled()
  await expect(dialog.locator('[data-day="2026-08-25"]')).toBeEnabled()
  await dialog.locator('[data-day="2026-08-25"]').click()
  await expect(dialog).toHaveCount(0)

  await expect(calendarButton(page)).toContainText('Tue Aug 25, 2026')
  await expect(tradeRows(page)).toHaveCount(1)
  await expect(tradeRow(page, 'Oct Strangle')).toBeVisible()

  const open = (await (await request.get('/api/v1/trades')).json()) as TradesResponse
  expect(open.trades.map((trade) => trade.id)).toEqual(['oct-strangle-2026-08-24'])
  const closed = (await (await request.get('/api/v1/trades/closed')).json()) as ClosedTradesResponse
  expect(closed.trades.map((trade) => trade.name)).toEqual(['Sep Put Spread'])

  await page.getByRole('button', { name: 'Closed', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Expand Sep Put Spread', exact: true })).toBeVisible()
})

test('Aug 7 shows no open positions, and Live brings all three open trades back', async ({ page, request }) => {
  await gotoApp(page, { selected: [...DEMO_BOOK_TRADE_IDS] })
  await expect(tradeRows(page)).toHaveCount(3)

  // Through the API, so the move does not depend on paging the calendar.
  const moved = await request.put('/api/v1/time', { data: { date: '2026-08-07' } })
  expect(moved.ok()).toBe(true)
  await page.reload()
  await expect(page.getByRole('banner').getByText('HISTORY · fixture')).toBeVisible()
  await expect(calendarButton(page)).toContainText('Fri Aug 7, 2026')
  await expect(positionsTable(page)).toHaveCount(0)
  await expect(page.getByText(/No open trades/)).toBeVisible()

  await bar(page).getByRole('button', { name: 'Live', exact: true }).click()
  await expect(calendarButton(page)).toContainText('Aug 31, 2026')
  await expect(page.getByRole('banner').getByText('DEMO · fixture')).toBeVisible()
  await expect(tradeRows(page)).toHaveCount(3)
  // …still selected: a travelled date never costs the persisted selection
  // (the ids were parked while the as-of book did not hold them).
  for (const name of ['Oct Strangle', 'Nov Condor', 'XSP Hedge']) {
    await expect(tradeRow(page, name)).toBeVisible()
    await expect(page.getByRole('checkbox', { name: `Select ${name}`, exact: true })).toBeChecked()
  }
  const time = (await (await request.get('/api/v1/time')).json()) as TimeTravel
  expect(time.live).toBe(true)
})

test('a refused move says why, inline, and leaves the app where it was', async ({ page, request }) => {
  // The server refuses a closed market day with a sentence and changes nothing.
  const refused = await request.put('/api/v1/time', { data: { date: '2026-08-29' } })
  expect(refused.status()).toBe(422)
  expect(((await request.get('/api/v1/time').then((r) => r.json())) as TimeTravel).live).toBe(true)

  // The bar never offers that move, so the UI's refusal path is driven with
  // the server's own `no-history` problem shape in front of the real route.
  await gotoApp(page)
  const detail = 'Option data is not available for 2026-08-28 12:00 New York time: fixture has none'
  await page.route('**/api/v1/time', async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback()
    return route.fulfill({
      status: 422,
      contentType: 'application/problem+json',
      body: JSON.stringify({
        type: 'https://wingspan.invalid/problems/no-history',
        title: 'Unprocessable Entity',
        status: 422,
        detail,
      }),
    })
  })
  await bar(page).getByRole('button', { name: 'Back one day', exact: true }).click()
  await expect(page.getByRole('alert').filter({ hasText: detail })).toBeVisible()
  await expect(calendarButton(page)).toContainText('Aug 31, 2026')
  await expect(page.getByRole('banner').getByText('DEMO · fixture')).toBeVisible()
  await page.unroute('**/api/v1/time')
})

test('the bar fits the tab row at 1280 px without wrapping or growing it', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  await gotoApp(page)
  const nav = page.locator('nav').first()
  const tab = nav.getByRole('button', { name: 'Positions', exact: true })
  const navBox = await nav.boundingBox()
  const tabBox = await tab.boundingBox()
  const live = await bar(page).getByRole('button', { name: 'Live', exact: true }).boundingBox()
  const back = await bar(page).getByRole('button', { name: 'Back one day', exact: true }).boundingBox()
  expect(navBox && tabBox && live && back).toBeTruthy()
  if (!navBox || !tabBox || !live || !back) return
  // One line: the tab sets the row's height (plus its border), and the bar's
  // first and last buttons sit on the same line as the tabs.
  expect(navBox.height).toBeLessThanOrEqual(tabBox.height + 2)
  expect(Math.abs(live.y + live.height / 2 - (back.y + back.height / 2))).toBeLessThan(2)
  expect(live.x + live.width).toBeLessThanOrEqual(navBox.x + navBox.width)
})
