/**
 * Accounts (`docs/IPC.md` §Accounts): the status-bar account menu, creating a
 * model account, and Commit on the Model tab — against the demo server
 * (:8791), whose state dir holds the model accounts these tests create.
 *
 * There is no delete command, so every run names its account uniquely; the
 * serve script clears `accounts/*.csv` and `accounts.json` on a fresh start.
 * `afterEach` puts the source back on the demo book for the specs that share
 * this server.
 */

import { resolve } from 'node:path'
import { expect, test, type Page } from '@playwright/test'
import type { AccountsResponse } from '../src/api/types'
import { DEMO_BASE_URL } from '../playwright.config'
import { REPO_ROOT, gotoApp, openAccountMenu, stageLegsCsv, tradeRows, tradeRow } from './helpers'

test.use({ baseURL: DEMO_BASE_URL })

const DEMO_BUTTON = 'Account: demo book'
const STAGE_ROOT = resolve(REPO_ROOT, 'target/e2e-source')
const IMPORT_CSV = resolve(STAGE_ROOT, 'accounts-import.csv')

test.afterEach(async ({ request }) => {
  await request.delete('/api/v1/trades/source')
})

/** A name no earlier run has used (accounts cannot be deleted). */
function uniqueName(): string {
  return `E2E lab ${Date.now().toString(36)}`
}

async function createAccount(page: Page, name: string): Promise<void> {
  const menu = await openAccountMenu(page, DEMO_BUTTON)
  await menu.getByRole('menuitem', { name: 'New account…' }).click()
  const dialog = page.getByRole('dialog', { name: 'New account' })
  await dialog.getByRole('textbox', { name: 'Account name' }).fill(name)
  await dialog.getByRole('button', { name: 'Create' }).click()
  await expect(dialog).toBeHidden()
  await expect(page.getByRole('button', { name: `Account: ${name}` })).toBeVisible()
}

test('the account button opens the menu with the active account checked', async ({ page, request }) => {
  await gotoApp(page)
  const menu = await openAccountMenu(page, DEMO_BUTTON)
  await expect(menu.getByRole('menuitem', { name: 'New account…' })).toBeVisible()
  await expect(menu.getByRole('menuitem', { name: 'Import sheet or CSV…' })).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(menu).toBeHidden()

  // After an import the CSV is the active, checked row, tagged as a csv.
  await stageLegsCsv(IMPORT_CSV)
  const put = await request.put('/api/v1/trades/source', {
    data: { source: { kind: 'csv', path: IMPORT_CSV } },
  })
  expect(put.ok()).toBeTruthy()
  await page.reload()
  const menu2 = await openAccountMenu(page, 'Account: accounts-import.csv')
  const row = menu2.getByRole('menuitemradio', { name: /accounts-import\.csv/ })
  await expect(row).toHaveAttribute('aria-checked', 'true')
  await expect(row).toContainText('csv')
  const accounts = (await (await request.get('/api/v1/accounts')).json()) as AccountsResponse
  expect(accounts.accounts.filter((a) => a.active)).toHaveLength(1)
})

test('New account creates and switches to an empty model account', async ({ page, request }) => {
  const name = uniqueName()
  await gotoApp(page)
  await createAccount(page, name)
  await expect(tradeRows(page)).toHaveCount(0)

  const menu = await openAccountMenu(page, `Account: ${name}`)
  const row = menu.getByRole('menuitemradio', { name: new RegExp(name) })
  await expect(row).toHaveAttribute('aria-checked', 'true')
  await expect(row).toContainText('model')
  const accounts = (await (await request.get('/api/v1/accounts')).json()) as AccountsResponse
  const mine = accounts.accounts.find((a) => a.name === name)
  expect(mine?.kind).toBe('model')
  expect(mine?.writable).toBe(true)
  expect(mine?.fees?.fee_per_contract).toBeCloseTo(1.26)
})

test('Commit is disabled on a non-model account', async ({ page }) => {
  await gotoApp(page, { tab: 'model' })
  const commit = page.getByRole('region', { name: 'Model ticket' }).getByRole('button', { name: 'Commit' })
  await expect(commit).toBeVisible()
  await expect(commit).toHaveAttribute('aria-disabled', 'true')
  await expect(commit).toHaveAttribute('title', /Commit is for model accounts/)
})

test('model a leg, Commit it as a new trade, then close it with Close + Commit', async ({ page }) => {
  const name = uniqueName()
  const trade = 'E2E put'
  await gotoApp(page, { tab: 'model' })
  await createAccount(page, name)

  const ticket = page.getByRole('region', { name: 'Model ticket' })
  const commit = ticket.getByRole('button', { name: 'Commit' })
  await expect(commit).toHaveAttribute('aria-disabled', 'true') // nothing modeled yet

  // An empty account holds nothing, so the chain opens on the nearest
  // expiration rather than the demo book's October: open the monthly.
  await page
    .getByRole('toolbar', { name: 'Expirations' })
    .getByRole('button', { name: /^16 OCT 26 · \d+d · AM, SPX, monthly/ })
    .click()
  await page.getByRole('group', { name: 'Strikes around spot' }).getByRole('button', { name: 'All' }).click()
  const cell = page.getByRole('spinbutton', { name: 'Model quantity, SPX 16 Oct 26 7500 put' })
  await cell.fill('1')
  await cell.press('Enter')
  await expect(commit).toHaveAttribute('aria-disabled', 'false')

  await commit.click()
  const dialog = page.getByRole('dialog', { name: new RegExp(`Commit to ${name}`) })
  await expect(dialog.getByRole('textbox', { name: /^Price for SPX 16 OCT 26 7500 P/ })).not.toHaveValue('')
  await dialog.getByRole('textbox', { name: 'New trade name' }).fill(trade)
  await expect(dialog.getByLabel('Commit preview')).toContainText('1 added')
  const submit = dialog.getByRole('button', { name: 'Commit', exact: true })
  await expect(submit).toBeEnabled()
  await submit.click()
  // The dialog turns into its confirmation, titled "Committed".
  const confirmation = page.getByRole('dialog', { name: 'Committed' })
  await expect(confirmation.getByRole('status')).toContainText(`Committed to ${name}`)
  await confirmation.getByRole('button', { name: 'Done' }).click()

  // The modeled legs are gone and the trade is in the book.
  await expect(ticket.getByText('No modeled legs')).toBeVisible()
  await page.getByRole('navigation').getByRole('button', { name: /^Positions/ }).click()
  await expect(tradeRows(page)).toHaveCount(1)
  const row = tradeRow(page, trade)
  await expect(row).toBeVisible()

  // Close it: select it, Close models the buy-back, Commit closes the row.
  await row.getByRole('checkbox', { name: `Select ${trade}`, exact: true }).check()
  await page.getByRole('navigation').getByRole('button', { name: /^Model/ }).click()
  await page.getByRole('region', { name: 'Trade setups' }).getByRole('button', { name: 'Close' }).click()
  await expect(ticket.getByRole('list', { name: 'Modeled legs' }).getByRole('listitem')).toHaveCount(1)
  await commit.click()
  const closeDialog = page.getByRole('dialog', { name: new RegExp(`Commit to ${name}`) })
  await expect(closeDialog.getByLabel('Commit preview')).toContainText('1 row closed')
  await closeDialog.getByRole('button', { name: 'Commit', exact: true }).click()
  const closed = page.getByRole('dialog', { name: 'Committed' })
  await expect(closed.getByRole('status')).toContainText('1 closed')
  await closed.getByRole('button', { name: 'Done' }).click()
  await page.getByRole('navigation').getByRole('button', { name: /^Positions/ }).click()
  await expect(tradeRows(page)).toHaveCount(0)
})

