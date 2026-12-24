/**
 * Shares and index units (0.10.0), on the demo server on :8791: model them on
 * the Model tab's underlying row, see the ticket, the order line and the
 * graph, commit a covered call to a model account, read it back on Positions
 * and close it with Close + Commit.
 *
 * The active underlying and trade source are server state shared by the whole
 * serial suite, so `afterEach` puts SPX and the demo book back.
 */

import { expect, test, type Locator, type Page } from '@playwright/test'
import type { UnderlyingsResponse } from '../src/api/types'
import { DEMO_BASE_URL } from '../playwright.config'
import {
  collectConsoleErrors,
  gotoApp,
  openAccountMenu,
  positionsTable,
  tradeRow,
  tradeRows,
} from './helpers'

test.use({ baseURL: DEMO_BASE_URL })

test.afterEach(async ({ request }) => {
  const response = await request.put('/api/v1/underlyings/active', { data: { symbol: 'SPX' } })
  expect(response.ok()).toBe(true)
  expect(((await response.json()) as UnderlyingsResponse).active).toBe('SPX')
  await request.delete('/api/v1/trades/source')
})

const row = (page: Page): Locator => page.getByRole('region', { name: 'Underlying' })
const cell = (page: Page, col: string): Locator => row(page).locator(`td[data-col="${col}"]`)
const ticket = (page: Page): Locator => page.getByRole('region', { name: 'Model ticket' })
const ticketLines = (page: Page): Locator =>
  ticket(page).getByRole('list', { name: 'Modeled legs' }).getByRole('listitem')
const orders = (page: Page): Locator => ticket(page).getByRole('group', { name: 'Orders' })
const symbolBox = (page: Page): Locator => page.getByRole('combobox', { name: 'Symbol' })
const nav = (page: Page, name: RegExp): Locator =>
  page.getByRole('navigation').getByRole('button', { name })

async function createAccount(page: Page, name: string): Promise<void> {
  const menu = await openAccountMenu(page, 'Account: demo book')
  await menu.getByRole('menuitem', { name: 'New account…' }).click()
  const dialog = page.getByRole('dialog', { name: 'New account' })
  await dialog.getByRole('textbox', { name: 'Account name' }).fill(name)
  await dialog.getByRole('button', { name: 'Create' }).click()
  await expect(dialog).toBeHidden()
  await expect(page.getByRole('button', { name: `Account: ${name}` })).toBeVisible()
}

async function typeQty(input: Locator, qty: string): Promise<void> {
  await input.fill(qty)
  await input.press('Enter')
}

test('ACME shares and a short call: model, commit as a covered call, close', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page)
  const account = `E2E shares ${Date.now().toString(36)}`
  const trade = 'E2E covered call'
  await gotoApp(page, { tab: 'model' })
  await createAccount(page, account)
  await symbolBox(page).fill('acme')
  await symbolBox(page).press('Enter')
  await expect(row(page).getByRole('rowheader')).toHaveText('ACME')

  // The row.
  await expect(cell(page, 'last')).toHaveText('187.50')
  for (const col of ['open', 'high', 'low']) await expect(cell(page, col)).toHaveText(/^\d+\.\d\d$/)
  await expect(cell(page, 'iv')).toHaveText(/^\d+\.\d%$/)
  await expect(cell(page, 'pos')).toHaveText('')

  // Shares: the ticket, the order line and the graph.
  await typeQty(row(page).getByRole('spinbutton', { name: 'Model quantity, ACME shares' }), '100')
  await expect(ticketLines(page)).toHaveCount(1)
  await expect(ticketLines(page)).toContainText('ACME shares')
  await expect(orders(page)).toContainText('BUY +100 ACME @187.50 LMT')
  await page.getByRole('button', { name: 'Risk graph', exact: true }).click()
  await expect(page.getByTestId('risk-chart')).toBeVisible()
  await expect(row(page)).toBeVisible()

  // A short call on top.
  await page.getByRole('button', { name: 'Chain', exact: true }).click()
  await page
    .getByRole('toolbar', { name: 'Expirations' })
    .getByRole('button', { name: /^16 OCT 26 / })
    .click()
  const call = page.getByTestId('chain-scroll').locator('tr[data-strike="200"]').getByRole('spinbutton').first()
  await typeQty(call, '-1')
  await expect(ticketLines(page)).toHaveCount(2)

  // Commit as a new trade.
  await ticket(page).getByRole('button', { name: 'Commit' }).click()
  const dialog = page.getByRole('dialog', { name: `Commit to ${account}` })
  await expect(dialog.getByRole('textbox', { name: 'Price for ACME shares' })).toHaveValue('187.50')
  await dialog.getByRole('textbox', { name: 'New trade name' }).fill(trade)
  await expect(dialog.getByLabel('Commit preview')).toContainText('2 added')
  await dialog.getByRole('button', { name: 'Commit', exact: true }).click()
  const committed = page.getByRole('dialog', { name: 'Committed' })
  await expect(committed.getByRole('status')).toContainText(`Committed to ${account}`)
  await committed.getByRole('button', { name: 'Done' }).click()
  await expect(ticket(page).getByText('No modeled legs')).toBeVisible()
  await expect(cell(page, 'pos')).toHaveText('+100')

  // Positions lists the shares.
  await nav(page, /^Positions/).click()
  await expect(tradeRows(page)).toHaveCount(1)
  await positionsTable(page).getByRole('button', { name: `Expand ${trade} legs` }).click()
  await expect(positionsTable(page).getByText('ACME shares', { exact: true })).toBeVisible()
  await tradeRow(page, trade)
    .getByRole('checkbox', { name: `Select ${trade}`, exact: true })
    .check()

  // Close + Commit empties it.
  await nav(page, /^Model/).click()
  await page.getByRole('region', { name: 'Trade setups' }).getByRole('button', { name: 'Close' }).click()
  await expect(ticketLines(page)).toHaveCount(2)
  await ticket(page).getByRole('button', { name: 'Commit' }).click()
  const closeDialog = page.getByRole('dialog', { name: `Commit to ${account}` })
  await expect(closeDialog.getByLabel('Commit preview')).toContainText('2 rows closed')
  await closeDialog.getByRole('button', { name: 'Commit', exact: true }).click()
  await page.getByRole('dialog', { name: 'Committed' }).getByRole('button', { name: 'Done' }).click()
  await expect(cell(page, 'pos')).toHaveText('')
  await nav(page, /^Positions/).click()
  await expect(tradeRows(page)).toHaveCount(0)

  expect(consoleErrors).toEqual([])
})

test('XSP units have no order line, only the note', async ({ page }) => {
  await gotoApp(page, { tab: 'model' })
  await page.getByRole('group', { name: 'Chain underlying' }).getByRole('button', { name: 'XSP' }).click()
  await expect(row(page).getByRole('rowheader')).toHaveText('XSP')
  await typeQty(row(page).getByRole('spinbutton', { name: 'Model quantity, XSP units' }), '10')
  await expect(ticketLines(page)).toContainText('XSP units')
  await expect(orders(page)).toContainText('XSP units are not tradable')
  await expect(orders(page)).not.toContainText('BUY +10')
})
