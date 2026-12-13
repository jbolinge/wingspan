/**
 * Accounts (`docs/IPC.md` §Accounts): the status-bar account menu, creating a
 * model account, and Commit on the Model tab — against the demo server
 * (:8791), whose state dir holds the model accounts these tests create.
 *
 * Every run names its account uniquely (an account left behind by a failed
 * run must not collide); the serve script clears `accounts/*.csv` and
 * `accounts.json` on a fresh start.
 * `afterEach` puts the source back on the demo book for the specs that share
 * this server.
 */

import { readFile, writeFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { expect, test, type Page } from '@playwright/test'
import type { AccountsResponse, ClosedTradesResponse, TradesResponse } from '../src/api/types'
import { DEMO_BASE_URL } from '../playwright.config'
import { REPO_ROOT, gotoApp, openAccountMenu, stageLegsCsv, tradeRows, tradeRow } from './helpers'

test.use({ baseURL: DEMO_BASE_URL })

const DEMO_BUTTON = 'Account: demo book'
const STAGE_ROOT = resolve(REPO_ROOT, 'target/e2e-source')
const IMPORT_CSV = resolve(STAGE_ROOT, 'accounts-import.csv')

test.afterEach(async ({ request }) => {
  await request.delete('/api/v1/trades/source')
})

/** A name no earlier run has used. */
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

// A held contract that expired before the demo's valuation date
// (2026-08-31) is no longer in the trade's `legs`: the server lists it in
// `expired_legs`. Since 0.7.0 a trade whose every leg has expired is closed
// on its last expiry (DOMAIN.md, "the fully-expired-trade rule"): it leaves
// Open positions and is listed under Closed at its settlement, with nothing
// written. A trade that still holds a live leg stays open with the expired one
// banked — Close must find the expired holding there too, and Commit records
// its settlement dated the expiry. The account's file is written straight
// into the demo server's state dir: a commit refuses to open an expired
// contract.
test('Close + Commit records an expired leg at its settlement, dated its expiry', async ({ page, request }) => {
  const name = uniqueName()
  const created = await request.post('/api/v1/accounts', { data: { name } })
  expect(created.ok()).toBeTruthy()
  const { account } = (await created.json()) as { account: { id: string } }
  const file = resolve(REPO_ROOT, 'target/e2e-state/demo/accounts', `${account.id}.csv`)
  const header = (await readFile(file, 'utf8')).split('\n')[0]
  // Lapsed: short 1 SPXW 28 Aug 26 5000P (far out of the money, so it settled
  // at 0) beside a live short SPXW 16 Oct 26 7000P. Gone: only an expired leg.
  await writeFile(
    file,
    `${header}\n` +
      `1,Lapsed,,SELL,1,2026-08-20,1.50,,,,Open,,2026-08-28,SPXW260828P5000,,Lapsed 2026-08-20||2026-08-20 10:00:00\n` +
      `1,Lapsed,,SELL,1,2026-08-20,30.00,,,,Open,,2026-10-16,SPXW261016P7000,,Lapsed 2026-08-20||2026-08-20 10:00:00\n` +
      `2,Gone,,SELL,1,2026-08-20,1.00,,,,Open,,2026-08-28,SPXW260828P4900,,Gone 2026-08-20||2026-08-20 10:00:00\n`,
  )
  expect((await request.post('/api/v1/reload')).ok()).toBeTruthy()

  // Gone is closed on its expiry, settled, and not under Open positions.
  const open = (await (await request.get('/api/v1/trades')).json()) as TradesResponse
  expect(open.trades.map((trade) => trade.name)).toEqual(['Lapsed'])
  const closedBook = (await (await request.get('/api/v1/trades/closed')).json()) as ClosedTradesResponse
  expect(closedBook.trades.map((trade) => [trade.name, trade.closed_on])).toEqual([['Gone', '2026-08-28']])

  await gotoApp(page)
  await expect(tradeRows(page)).toHaveCount(1)
  const row = tradeRow(page, 'Lapsed')
  await expect(row).toBeVisible()
  await row.getByRole('checkbox', { name: 'Select Lapsed', exact: true }).check()
  await page.getByRole('navigation').getByRole('button', { name: /^Model/ }).click()
  const close = page.getByRole('region', { name: 'Trade setups' }).getByRole('button', { name: 'Close' })
  await expect(close).toBeEnabled()
  await close.click()
  const ticket = page.getByRole('region', { name: 'Model ticket' })
  const legs = ticket.getByRole('list', { name: 'Modeled legs' }).getByRole('listitem')
  await expect(legs).toHaveCount(2)
  await expect(legs.filter({ hasText: 'expired' })).toHaveCount(1)

  await ticket.getByRole('button', { name: 'Commit' }).click()
  const dialog = page.getByRole('dialog', { name: new RegExp(`Commit to ${name}`) })
  // The live leg is given its fill: the account was switched a moment ago,
  // and its contracts are quoted at the market's next refresh, not at once.
  await dialog.getByRole('textbox', { name: 'Price for SPXW 16 OCT 26 7000 P' }).fill('35.00')
  await expect(dialog.getByRole('textbox', { name: 'Price for SPXW 28 AUG 26 5000 P (settlement value)' })).not.toHaveValue('')
  await expect(dialog.getByLabel('Commit preview')).toContainText('2 rows closed')
  await dialog.getByRole('button', { name: 'Commit', exact: true }).click()
  const done = page.getByRole('dialog', { name: 'Committed' })
  await expect(done.getByRole('status')).toContainText('2 closed')
  await done.getByRole('button', { name: 'Done' }).click()

  // The expired leg closed on its expiry at 0.00, no fee and no close
  // instant; the live one closed today. Nothing is left open.
  const written = await readFile(file, 'utf8')
  expect(written).toContain(',SELL,1,2026-08-20,1.50,2026-08-28,0.00,,Closed,')
  // The live close carries its instant (demo present, Chicago clock) in Key field 4.
  expect(written).toContain(
    ',SELL,1,2026-08-20,30.00,2026-08-31,35.00,,Closed,1.26,2026-10-16,SPXW261016P7000,,Lapsed 2026-08-20||2026-08-20 10:00:00||2026-08-31 11:00:00',
  )
  await page.getByRole('navigation').getByRole('button', { name: /^Positions/ }).click()
  await expect(tradeRows(page)).toHaveCount(0)
})

test('delete a model account behind a confirmation'
, async ({ page, request }) => {
  const name = uniqueName()
  await gotoApp(page)
  await createAccount(page, name)

  // Cancel keeps it.
  let menu = await openAccountMenu(page, `Account: ${name}`)
  // One Delete per model row — earlier specs leave theirs — and none on the
  // demo, live or imported rows.
  const listed = (await (await request.get('/api/v1/accounts')).json()) as AccountsResponse
  await expect(menu.getByRole('menuitem', { name: /^Delete / })).toHaveCount(
    listed.accounts.filter((a) => a.kind === 'model').length,
  )
  await menu.getByRole('menuitem', { name: `Delete ${name}` }).click()
  let dialog = page.getByRole('dialog', { name: `Delete account — ${name}` })
  await expect(dialog).toContainText('cannot be undone')
  await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused()
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(dialog).toBeHidden()
  menu = await openAccountMenu(page, `Account: ${name}`)
  await expect(menu.getByRole('menuitemradio', { name: new RegExp(name) })).toBeVisible()

  // Confirm removes it: the active account goes the way Clear goes (back to
  // the demo book here), and the menu no longer lists it.
  await menu.getByRole('menuitem', { name: `Delete ${name}` }).click()
  dialog = page.getByRole('dialog', { name: `Delete account — ${name}` })
  await dialog.getByRole('button', { name: 'Delete account' }).click()
  await expect(dialog).toBeHidden()
  menu = await openAccountMenu(page, DEMO_BUTTON)
  await expect(menu.getByRole('menuitemradio', { name: new RegExp(name) })).toHaveCount(0)
  await page.keyboard.press('Escape')
  const accounts = (await (await request.get('/api/v1/accounts')).json()) as AccountsResponse
  expect(accounts.accounts.some((a) => a.name === name)).toBe(false)
})
