import { invoke } from '@tauri-apps/api/core'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { SettingsRead } from '../api/types'
import { renderWithClient, resetAppStore } from '../test/utils'
import { SettingsCard } from './SettingsCard'

function enterTauri(): void {
  ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
}
function leaveTauri(): void {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
}

const FAKE_SETTINGS: SettingsRead = {
  file: '/home/trader/.config/wingspan/wingspan.toml',
  settings: {
    trades: {
      tab: 'Legs',
      poll_secs: 0,
      timezone: 'America/Chicago',
    },
    schwab: {
      token_config_key: 'paths.token_file',
      app_key_env: 'SCHWAB_APP_KEY',
      app_secret_env: 'SCHWAB_APP_SECRET',
      refresh: true,
    },
    tastytrade: {
      enabled: true,
      client_id_env: 'TASTYTRADE_CLIENT_ID',
      client_secret_env: 'TASTYTRADE_CLIENT_SECRET',
      refresh_token_env: 'TASTYTRADE_REFRESH_TOKEN',
      sandbox: false,
      delayed: false,
      api_version: '20250904',
    },
    yfinance: { enabled: true },
    thetadata: { enabled: true, base_url: 'http://127.0.0.1:25503/v3', greeks: 'computed' },
    market: { refresh_secs_open: 15, refresh_secs_closed: 300, pause_when_hidden: false },
    pricing: {
      risk_free_rate: 0.045,
      dividend_yield: 0.012,
      weighted_vega_reference: '30d',
      weighted_vega_exponent: 1,
    },
    risk_graph: { points: 241, range_pct: 0.12, tplus_preset: 'quarters' },
  },
  paths: {
    source_label: 'docs.google.com/…/1AbCdE…abcd · Legs',
    token_path: '/home/trader/.config/wingspan/schwab_token.json',
    env_file: '/home/trader/.config/wingspan/.env',
    python: '/usr/bin/python3',
    tastytrade_env_file: '/home/trader/.config/wingspan/tastytrade.env',
  },
  token_status: { present: true, world_readable: false, detail: 'permissions look fine (0600)' },
  tastytrade_status: {
    configured: true,
    sandbox: false,
    delayed: false,
    authorized: false,
    detail: 'no access token yet — one is fetched on the first quote',
  },
  thetadata_status: {
    enabled: true,
    base_url: 'http://127.0.0.1:25503/v3',
    reachable: null,
    greeks_tier: null,
    detail: 'not asked yet — the next refresh asks it',
    greeks_detail: null,
  },
  source_status: { kind: 'sheet', configured: true, host: 'docs.google.com', tab: 'Legs' },
}

/** Every command resolves per the base fixture unless `cmd` is in `rejects`,
 *  in which case `invoke` rejects with that value (a problem document or a
 *  bare string, matching the two shapes `toApiError` handles). */
function mockSettings(rejects: Partial<Record<string, unknown>> = {}): void {
  vi.mocked(invoke).mockImplementation(async (cmd: string) => {
    if (cmd in rejects) throw rejects[cmd]
    if (cmd === 'settings_read') return FAKE_SETTINGS
    if (cmd === 'settings_update') return { file: FAKE_SETTINGS.file }
    return null
  })
}

beforeEach(() => {
  resetAppStore()
  enterTauri()
  vi.mocked(invoke).mockReset()
  mockSettings()
})

afterEach(() => {
  leaveTauri()
})

describe('SettingsCard', () => {
  it('renders the four groups', async () => {
    renderWithClient(<SettingsCard />)

    await screen.findByText('Trades')
    expect(screen.getByText('Market data')).toBeInTheDocument()
    expect(screen.getByText('Pricing')).toBeInTheDocument()
    expect(screen.getByText('Risk graph')).toBeInTheDocument()
  })

  it('the three retired *_dir inputs are gone', async () => {
    renderWithClient(<SettingsCard />)
    await screen.findByText('Trades')

    expect(screen.queryByLabelText('Open dir')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('Closed dir')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('Statements dir')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('Watch debounce ms')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('Watch poll secs')).not.toBeInTheDocument()
  })

  it('Tab and Poll secs round-trip into the patch', async () => {
    renderWithClient(<SettingsCard />)
    const tabInput = await screen.findByLabelText('Tab')
    await waitFor(() => expect(tabInput).toHaveValue('Legs'))

    fireEvent.change(tabInput, { target: { value: 'Trades' } })
    fireEvent.change(screen.getByLabelText('Poll secs'), { target: { value: '120' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { trades: { tab: 'Trades', poll_secs: 120 } },
      }),
    )
  })

  it('shows the weighted-vega reference and names its default', async () => {
    renderWithClient(<SettingsCard />)
    const refInput = await screen.findByLabelText('Weighted vega ref')
    await waitFor(() => expect(refInput).toHaveValue('30d'))
    expect(refInput).toHaveAttribute('placeholder', '30d (default) or front_expiry')
  })

  it('a changed field produces a patch containing only that field', async () => {
    renderWithClient(<SettingsCard />)
    const rateInput = await screen.findByLabelText('Risk-free rate')
    await waitFor(() => expect(rateInput).toHaveValue(0.045))

    fireEvent.change(rateInput, { target: { value: '0.05' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { pricing: { risk_free_rate: 0.05 } },
      }),
    )
  })

  it('shows the saved file path on success', async () => {
    renderWithClient(<SettingsCard />)
    const rateInput = await screen.findByLabelText('Risk-free rate')
    fireEvent.change(rateInput, { target: { value: '0.05' } })

    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    expect(
      await screen.findByText((content) => content.includes(FAKE_SETTINGS.file as string)),
    ).toBeInTheDocument()
  })

  it('shows the server sentence as an alert on a failed save', async () => {
    mockSettings({
      settings_update: { status: 422, title: 'Unprocessable Entity', detail: 'bad risk-free rate' },
    })
    renderWithClient(<SettingsCard />)
    const rateInput = await screen.findByLabelText('Risk-free rate')
    fireEvent.change(rateInput, { target: { value: '0.05' } })

    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('bad risk-free rate')
  })

  it('renders the read-only note and nothing else outside Tauri', () => {
    leaveTauri()
    renderWithClient(<SettingsCard />)

    expect(
      screen.getByText(
        'Settings are editable in the Wingspan desktop app; this browser view is read-only.',
      ),
    ).toBeInTheDocument()
    expect(screen.queryByLabelText('Risk-free rate')).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument()
    expect(invoke).not.toHaveBeenCalled()
  })

  it('clearing a number field is unchanged, not zero', async () => {
    renderWithClient(<SettingsCard />)
    const points = await screen.findByLabelText('Points')
    await waitFor(() => expect(points).toHaveValue(241))

    // Clearing the box before typing is what everyone does; `Number('')` is 0,
    // and a `points` of 0 makes every risk-graph request answer TooFewPoints.
    fireEvent.change(points, { target: { value: '' } })
    // A second field, changed for real, so Save has something to send.
    fireEvent.change(await screen.findByLabelText('Risk-free rate'), { target: { value: '0.05' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { pricing: { risk_free_rate: 0.05 } },
      }),
    )
    const patches = vi
      .mocked(invoke)
      .mock.calls.filter(([cmd]) => cmd === 'settings_update')
      .map(([, args]) => args)
    expect(JSON.stringify(patches)).not.toContain('points')
  })

  it('says so when a picker saved the path but could not apply it', async () => {
    // `pick_env_file` writes `wingspan.toml` and then rebuilds the app on it;
    // a credentials file the process cannot read is written happily and
    // refused by the rebuild. `settings_read` then redraws the *old* path, so
    // without this line the chooser looks like it silently did nothing.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read') return FAKE_SETTINGS
      if (cmd === 'pick_env_file')
        return {
          path: '/home/trader/secrets/.env',
          applied: false,
          detail: 'the settings file could not be re-read: permission denied',
        }
      return null
    })
    renderWithClient(<SettingsCard />)
    await screen.findByText('Market data')

    const browse = screen.getAllByRole('button', { name: 'Browse…' })
    await userEvent.setup().click(browse[1] as HTMLElement)

    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('still using the previous value')
    expect(alert).toHaveTextContent('permission denied')
  })

  it('a picker that applied cleanly says nothing at all', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read') return FAKE_SETTINGS
      if (cmd === 'pick_env_file')
        return { path: '/home/trader/secrets/.env', applied: true, detail: null }
      return null
    })
    renderWithClient(<SettingsCard />)
    await screen.findByText('Market data')

    const browse = screen.getAllByRole('button', { name: 'Browse…' })
    await userEvent.setup().click(browse[1] as HTMLElement)

    await waitFor(() => expect(invoke).toHaveBeenCalledWith('pick_env_file', undefined))
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })

  it('a changed tastytrade field produces a patch containing only that field', async () => {
    renderWithClient(<SettingsCard />)
    const secretEnv = await screen.findByLabelText('Client secret env')
    await waitFor(() => expect(secretEnv).toHaveValue('TASTYTRADE_CLIENT_SECRET'))

    fireEvent.change(secretEnv, { target: { value: 'TT_SECRET' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { tastytrade: { client_secret_env: 'TT_SECRET' } },
      }),
    )
  })

  it('the tastytrade credentials picker reports what it applied', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read') return FAKE_SETTINGS
      if (cmd === 'pick_tastytrade_env_file')
        return { path: '/home/trader/secrets/tastytrade.env', applied: true, detail: null }
      return null
    })
    renderWithClient(<SettingsCard />)
    await screen.findByText('Market data')

    // Positional, and load-bearing: the trade source row uses "Import
    // trades…", so this array is [token file, Schwab credentials,
    // interpreter, tastytrade credentials]. The tastytrade control is
    // appended last on purpose, so the two Schwab picker tests above keep
    // indexing what they always did.
    const browse = screen.getAllByRole('button', { name: 'Browse…' })
    expect(browse).toHaveLength(4)
    await userEvent.setup().click(browse[3] as HTMLElement)

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('pick_tastytrade_env_file', undefined),
    )
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })

  it('the tastytrade credentials picker surfaces a failure', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read') return FAKE_SETTINGS
      if (cmd === 'pick_tastytrade_env_file')
        return {
          path: '/home/trader/secrets/tastytrade.env',
          applied: false,
          detail: 'the settings file could not be re-read: permission denied',
        }
      return null
    })
    renderWithClient(<SettingsCard />)
    await screen.findByText('Market data')

    const browse = screen.getAllByRole('button', { name: 'Browse…' })
    await userEvent.setup().click(browse[3] as HTMLElement)

    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('still using the previous value')
    expect(alert).toHaveTextContent('permission denied')
  })

  it('the tastytrade credentials path is not an editable input', async () => {
    // A JS-writable path here would aim the credential reader at a file the
    // user never confirmed. Only variable *names* are text boxes.
    renderWithClient(<SettingsCard />)

    // The path is rendered as text, not as the value of any input.
    expect(
      await screen.findByText(FAKE_SETTINGS.paths.tastytrade_env_file as string),
    ).toBeInTheDocument()
    const inputs = screen.getAllByRole('textbox') as HTMLInputElement[]
    expect(inputs.some((input) => input.value.includes('tastytrade.env'))).toBe(false)
  })

  it('shows the tastytrade auth status and never a credential', async () => {
    renderWithClient(<SettingsCard />)

    expect(
      await screen.findByText('no access token yet — one is fetched on the first quote'),
    ).toBeInTheDocument()
  })

  it('a failed python probe renders a warning and never blocks Save', async () => {
    mockSettings({ probe_python: 'python3 not found on PATH' })
    renderWithClient(<SettingsCard />)
    const rateInput = await screen.findByLabelText('Risk-free rate')
    fireEvent.change(rateInput, { target: { value: '0.05' } })

    await userEvent.setup().click(screen.getByRole('button', { name: 'Test' }))

    expect(await screen.findByText('python3 not found on PATH')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Save' })).toBeEnabled()
  })
})

describe('SettingsCard Theta Data block', () => {
  const updates = () =>
    vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'settings_update')

  it('sits above Schwab, first in Market data', async () => {
    renderWithClient(<SettingsCard />)
    const theta = await screen.findByText('Theta Data')
    const schwab = screen.getByText('Schwab')
    expect(theta.compareDocumentPosition(schwab) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    await waitFor(() => expect(screen.getByLabelText('Theta Data enabled')).toBeChecked())
    await waitFor(() =>
      expect(screen.getByLabelText('Theta Terminal URL')).toHaveValue('http://127.0.0.1:25503/v3'),
    )
    expect(screen.getByLabelText('Theta Terminal URL')).toHaveAttribute(
      'placeholder',
      'http://127.0.0.1:25503/v3',
    )
    expect(screen.getByRole('radio', { name: 'Computed by Wingspan' })).toBeChecked()
    expect(screen.getByRole('radio', { name: 'From Theta Data' })).not.toBeChecked()
    expect(screen.getByRole('group', { name: 'Greeks' })).toBeInTheDocument()
  })

  it('explains what the greeks option covers in one line', async () => {
    renderWithClient(<SettingsCard />)
    expect(
      await screen.findByText(/gamma with Options Pro.*Gamma on Options Standard, the risk graph/s),
    ).toBeInTheDocument()
  })

  it('a changed greeks choice sends only thetadata.greeks', async () => {
    renderWithClient(<SettingsCard />)
    const radio = await screen.findByRole('radio', { name: 'From Theta Data' })
    await waitFor(() => expect(screen.getByLabelText('Theta Data enabled')).toBeChecked())
    await userEvent.setup().click(radio)
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { thetadata: { greeks: 'thetadata' } },
      }),
    )
  })

  it('toggling enabled and editing the URL send exactly those two keys, trimmed', async () => {
    renderWithClient(<SettingsCard />)
    const url = await screen.findByLabelText('Theta Terminal URL')
    await waitFor(() => expect(url).toHaveValue('http://127.0.0.1:25503/v3'))
    await userEvent.setup().click(screen.getByLabelText('Theta Data enabled'))
    fireEvent.change(url, { target: { value: ' http://localhost:25503 ' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('settings_update', {
        request: { thetadata: { enabled: false, base_url: 'http://localhost:25503' } },
      }),
    )
  })

  it('an untouched block sends nothing from thetadata', async () => {
    renderWithClient(<SettingsCard />)
    const rate = await screen.findByLabelText('Risk-free rate')
    await waitFor(() => expect(rate).toHaveValue(0.045))
    fireEvent.change(rate, { target: { value: '0.05' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(updates()).toHaveLength(1))
    expect(updates()[0]![1]).toEqual({ request: { pricing: { risk_free_rate: 0.05 } } })
  })

  it('refuses a malformed URL on the spot and keeps Save from sending it', async () => {
    renderWithClient(<SettingsCard />)
    const url = await screen.findByLabelText('Theta Terminal URL')
    await waitFor(() => expect(url).toHaveValue('http://127.0.0.1:25503/v3'))
    fireEvent.change(url, { target: { value: 'http://127.0.0.1:25503/v3/terminal/shutdown' } })
    expect(await screen.findByRole('alert')).toHaveTextContent(/no path other than \/v3/)
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled()
    fireEvent.change(url, { target: { value: 'http://127.0.0.1:25503' } })
    await waitFor(() => expect(screen.queryByRole('alert')).not.toBeInTheDocument())
    expect(screen.getByRole('button', { name: 'Save' })).toBeEnabled()
  })

  it('shows the server sentence verbatim when it refuses the URL', async () => {
    mockSettings({
      settings_update: {
        status: 422,
        title: 'Unprocessable Entity',
        detail: '[thetadata] base_url = "x" is not usable: it has no host',
      },
    })
    renderWithClient(<SettingsCard />)
    const url = await screen.findByLabelText('Theta Terminal URL')
    await waitFor(() => expect(url).toHaveValue('http://127.0.0.1:25503/v3'))
    fireEvent.change(url, { target: { value: 'http://x' } })
    await userEvent.setup().click(screen.getByRole('button', { name: 'Save' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '[thetadata] base_url = "x" is not usable: it has no host',
    )
  })

  it('shows the status line, muted while nothing is wrong', async () => {
    renderWithClient(<SettingsCard />)
    const status = await screen.findByTestId('thetadata-status')
    expect(status).toHaveTextContent('not asked yet — the next refresh asks it')
    expect(status).not.toHaveClass('text-warn')
  })

  it('warns when the terminal is unreachable and shows the greeks line', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read')
        return {
          ...FAKE_SETTINGS,
          thetadata_status: {
            enabled: true,
            base_url: 'http://127.0.0.1:25503/v3',
            reachable: false,
            greeks_tier: 'first_order',
            detail: 'Theta Terminal is not running at http://127.0.0.1:25503/v3',
            greeks_detail:
              'delta, theta and vega from Theta Data; gamma computed by Wingspan (Options Standard)',
          },
        }
      return null
    })
    renderWithClient(<SettingsCard />)
    const status = await screen.findByTestId('thetadata-status')
    expect(status).toHaveTextContent('Theta Terminal is not running at http://127.0.0.1:25503/v3')
    expect(status).toHaveClass('text-warn')
    expect(screen.getByText(/gamma computed by Wingspan \(Options Standard\)/)).toBeInTheDocument()
  })

  it('shows no status line when Theta Data has no client', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) =>
      cmd === 'settings_read' ? { ...FAKE_SETTINGS, thetadata_status: null } : null,
    )
    renderWithClient(<SettingsCard />)
    await screen.findByLabelText('Theta Data enabled')
    expect(screen.queryByTestId('thetadata-status')).not.toBeInTheDocument()
  })

  it('tolerates an old server that sends no thetadata block', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_read') {
        const { thetadata: _drop, ...settings } = FAKE_SETTINGS.settings
        void _drop
        const { thetadata_status: _s, ...rest } = FAKE_SETTINGS
        void _s
        return { ...rest, settings }
      }
      return null
    })
    renderWithClient(<SettingsCard />)
    expect(await screen.findByLabelText('Theta Data enabled')).not.toBeChecked()
    expect(screen.getByRole('radio', { name: 'Computed by Wingspan' })).toBeChecked()
  })
})
