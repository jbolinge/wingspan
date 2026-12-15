/** Client-side shape check for `[thetadata] base_url`, mirroring the server's
 *  `normalize_base_url` rule (http/https, a host, no user name or password,
 *  no query, no fragment, no path other than `/v3`).
 *
 *  It only saves a round trip: the server validates again on Save and its
 *  sentence is what the trader sees if the two ever disagree. It does NOT
 *  rewrite the host (`localhost` stays `localhost` — the terminal answers 476
 *  when the spelling changes while it runs). */

/** The reason `raw` is unusable, or `null` when it looks fine. */
export function baseUrlProblem(raw: string): string | null {
  const text = raw.trim()
  if (text === '') return 'it is empty'
  let url: URL
  try {
    url = new URL(text)
  } catch {
    return `it is not a URL (${text})`
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    return 'it must start with http:// or https://'
  }
  if (url.hostname === '') return 'it has no host'
  if (url.username !== '' || url.password !== '') {
    return 'it must not carry a user name or password'
  }
  if (text.includes('?')) return 'it must not carry a query string'
  if (text.includes('#')) return 'it must not carry a fragment'
  const path = url.pathname.replace(/\/+$/, '')
  if (path !== '' && path !== '/v3') {
    return "it must be the terminal's address with no path other than /v3, like http://127.0.0.1:25503/v3"
  }
  return null
}
