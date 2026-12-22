/** Any optionable symbol (0.9.0), on the demo server on :8791: its book holds
 *  three SPX-group trades and one ACME put spread, and its fixture prices SPX,
 *  XSP and ACME only.
 *
 *  The active underlying is **server** state and the server is shared by the
 *  whole (serial) suite, so every test here puts SPX back in `afterEach`,
 *  pass or fail. */

import { expect, test, type Locator, type Page } from '@playwright/test'
import type { TradesResponse, UnderlyingsResponse } from '../src/api/types'
import { DEMO_BASE_URL } from '../playwright.config'
import {
  collectConsoleErrors,
  DEMO_ACME_TRADE_ID,
  gotoApp,
  graphReadout,
  tradeRow,
  tradeRows,
} from './helpers'

test.use({ baseURL: DEMO_BASE_URL })

test.afterEach(async ({ request }) => {
  const response = await request.put('/api/v1/underlyings/active', { data: { symbol: 'SPX' } })
  expect(response.ok()).toBe(true)
  expect(((await response.json()) as UnderlyingsResponse).active).toBe('SPX')
})

const STRANGLE = 'oct-strangle-2026-08-24'

const banner = (page: Page): Locator => page.getByRole('banner')
const symbolBox = (page: Page): Locator => page.getByRole('combobox', { name: 'Symbol' })
const pills = (page: Page): Locator => page.getByRole('group', { name: 'Chain underlying' })
const ticket = (page: Page): Locator => page.getByRole('region', { name: 'Model ticket' })
const legs = (page: Page): Locator =>
  ticket(page).getByRole('list', { name: 'Modeled legs' }).getByRole('listitem')

async function expectTape(page: Page, symbol: string, level: string): Promise<void> {
  await expect(banner(page).getByText(symbol, { exact: true })).toBeVisible()
  await expect(banner(page).getByText(level, { exact: true })).toBeVisible()
}

async function typeSymbol(page: Page, text: string): Promise<void> {
  await symbolBox(page).fill(text)
  await symbolBox(page).press('Enter')
}

test('switch by the box, model on ACME, come back by the pill with SPX intact', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page)
  await gotoApp(page, { tab: 'model', selected: [STRANGLE] })
  await expectTape(page, 'SPX', '7,750.00')
  await expect(symbolBox(page)).toHaveValue('')

  // 7500 is past the 32 strikes around spot: ask for them all.
  await page.getByRole('group', { name: 'Strikes around spot' }).getByRole('button', { name: 'All' }).click()
  // One SPX leg, on the strangle's own (held, so open) October monthly.
  const spxCell = page.getByRole('spinbutton', { name: 'Model quantity, SPX 16 Oct 26 7500 put' })
  await spxCell.fill('-1')
  await spxCell.press('Enter')
  await expect(legs(page)).toHaveCount(1)

  await typeSymbol(page, 'acme')
  await expectTape(page, 'ACME', '187.50')
  await expect(symbolBox(page)).toHaveValue('ACME')
  await expect(pills(page).getByRole('button', { name: 'SPX' })).toHaveAttribute('aria-pressed', 'false')
  await expect(pills(page).getByRole('button', { name: 'XSP' })).toHaveAttribute('aria-pressed', 'false')
  // The SPX leg is parked, not carried over.
  await expect(legs(page)).toHaveCount(0)
  for (const name of ['M200 CD', 'M200 CDS', 'STT']) {
    await expect(page.getByRole('button', { name, exact: true })).toBeDisabled()
  }

  // The American-style note, once.
  const note = page.getByRole('note')
  await expect(note).toContainText('ACME options are American-style')
  await page.getByRole('button', { name: 'Dismiss the ACME note' }).click()
  await expect(note).toHaveCount(0)

  // The ACME chain: strikes 2.5 apart, and a leg added from it.
  const chain = page.getByTestId('chain-scroll')
  await expect(chain.getByTestId('spot-row')).toContainText('ACME 187.50')
  await expect(chain.locator('tr[data-strike="172.5"]')).toBeVisible()
  const acmeCell = chain.locator('tr[data-strike="175"]').getByRole('spinbutton').nth(1)
  await acmeCell.fill('1')
  await acmeCell.press('Enter')
  await expect(legs(page)).toHaveCount(1)
  await expect(legs(page)).toContainText('ACME')
  await expect(ticket(page).getByRole('group', { name: 'Orders' })).toContainText('ACME 100')

  // The graph is ACME's: its axis, and breakevens read in dollars.
  await page.getByRole('button', { name: 'Risk graph', exact: true }).click()
  await expect(page.getByTestId('risk-chart')).toBeVisible()
  // Long the 175 put: it breaks even a few dollars under its strike.
  await expect(graphReadout(page, 'BE')).toHaveText(/^1[67]\d\.\d$/)
  await expect(page.locator('[data-unit="spot-override"]')).toHaveText('$')

  // Back by the pill (shown in graph view too): SPX's model and selection.
  await pills(page).getByRole('button', { name: 'SPX' }).click()
  await expectTape(page, 'SPX', '7,750.00')
  await expect(symbolBox(page)).toHaveValue('')
  await expect(legs(page)).toHaveCount(1)
  await expect(legs(page)).toContainText('7500')
  await page.getByRole('button', { name: 'Positions', exact: true }).click()
  await expect(tradeRows(page)).toHaveCount(3)
  await expect(page.getByRole('checkbox', { name: 'Select Oct Strangle', exact: true })).toBeChecked()

  expect(consoleErrors).toEqual([])
})

test('typed one after another, each symbol replaces the last, and xsp opens the XSP chain', async ({ page }) => {
  await gotoApp(page, { tab: 'model' })
  await expectTape(page, 'SPX', '7,750.00')
  await symbolBox(page).focus()
  for (const [typed, symbol, level] of [
    ['acme', 'ACME', '187.50'],
    ['xsp', 'XSP', '775.03'],
    ['acme', 'ACME', '187.50'],
    ['spx', 'SPX', '7,750.00'],
  ] as const) {
    await page.keyboard.type(typed)
    await page.keyboard.press('Enter')
    await expectTape(page, symbol, level)
    await expect(symbolBox(page)).toHaveValue(symbol === 'ACME' ? 'ACME' : '')
    // Read-only while a switch is on its way.
    await expect(symbolBox(page)).toBeEditable()
    await expect(symbolBox(page)).toBeFocused()
  }
})

test('the XSP pill from ACME switches to group SPX on the XSP chain', async ({ page, request }) => {
  const switched = await request.put('/api/v1/underlyings/active', { data: { symbol: 'ACME' } })
  expect(switched.ok()).toBe(true)
  const trades = (await (await request.get('/api/v1/trades')).json()) as TradesResponse
  expect(trades.trades.map((trade) => trade.id)).toEqual([DEMO_ACME_TRADE_ID])

  await gotoApp(page, { tab: 'positions' })
  await expect(tradeRow(page, 'ACME Put Spread')).toBeVisible()
  await page.getByRole('button', { name: /^Model/ }).click()
  await pills(page).getByRole('button', { name: 'XSP' }).click()
  await expect(pills(page).getByRole('button', { name: 'XSP' })).toHaveAttribute('aria-pressed', 'true')
  // Beside the XSP chain the tape is XSP's own level.
  await expectTape(page, 'XSP', '775.03')
  await expect(page.getByTestId('chain-scroll').getByTestId('spot-row')).toContainText('XSP 775.03')
})

test('a symbol nobody can price, or one that is not supported, is refused with its sentence', async ({
  page,
  request,
}) => {
  await gotoApp(page, { tab: 'model' })
  await expectTape(page, 'SPX', '7,750.00')

  await typeSymbol(page, 'ZZZZ')
  await expect(page.getByRole('alert').filter({ hasText: 'No price for ZZZZ' })).toBeVisible()
  await expectTape(page, 'SPX', '7,750.00')

  await typeSymbol(page, 'VIX')
  await expect(page.getByRole('alert').filter({ hasText: 'VIX options are not supported' })).toBeVisible()
  await expectTape(page, 'SPX', '7,750.00')

  const underlyings = (await (await request.get('/api/v1/underlyings')).json()) as UnderlyingsResponse
  expect(underlyings.active).toBe('SPX')
})
