import { describe, expect, it } from 'vitest'
import { baseUrlProblem } from './thetaUrl'

describe('baseUrlProblem', () => {
  it.each([
    'http://127.0.0.1:25503/v3',
    'http://127.0.0.1:25503',
    ' http://127.0.0.1:25503 ',
    'http://localhost:25503/v3/',
    'https://terminal.example.com',
    'http://[::1]:25503/v3',
  ])('accepts %s', (url) => {
    expect(baseUrlProblem(url)).toBeNull()
  })

  it.each([
    ['', 'it is empty'],
    ['   ', 'it is empty'],
    ['localhost:25503', 'it must start with http:// or https://'],
    ['ftp://127.0.0.1/v3', 'it must start with http:// or https://'],
    ['http://user:pw@127.0.0.1:25503', 'it must not carry a user name or password'],
    ['http://127.0.0.1:25503/v3?x=1', 'it must not carry a query string'],
    ['http://127.0.0.1:25503/v3?', 'it must not carry a query string'],
    ['http://127.0.0.1:25503/v3#top', 'it must not carry a fragment'],
  ])('refuses %j with the server sentence', (url, reason) => {
    expect(baseUrlProblem(url)).toBe(reason)
  })

  it('refuses a path other than /v3, shutdown included', () => {
    expect(baseUrlProblem('http://127.0.0.1:25503/v3/terminal/shutdown')).toMatch(/no path other than \/v3/)
    expect(baseUrlProblem('http://127.0.0.1:25503/v2')).toMatch(/no path other than \/v3/)
  })

  it('is not fooled by a bare word', () => {
    expect(baseUrlProblem('not a url')).toMatch(/^it is not a URL/)
  })
})
