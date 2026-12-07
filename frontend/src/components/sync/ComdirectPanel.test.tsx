import '@testing-library/jest-dom/vitest'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const { get, post } = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn() }))
vi.mock('@/lib/api-client', () => ({ api: { get, post, delete: vi.fn() } }))
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string, values?: { number?: string }) => values?.number ?? key }),
}))

const { ComdirectPanel } = await import('./ComdirectPanel')
const disconnected = { status: 'DISCONNECTED', expiresAt: null, lastSyncedAt: null, lastError: null }

function showPanel(onConnected?: () => void) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  render(<QueryClientProvider client={client}><ComdirectPanel onConnected={onConnected} /></QueryClientProvider>)
  return client
}

describe('comdirect setup', () => {
  beforeEach(() => {
    get.mockReset().mockResolvedValue({ data: disconnected })
    post.mockReset()
  })

  it('clears credentials after submission and waits for TAN approval and an explicit depot selection', async () => {
    post.mockImplementation((path: string) => {
      switch (path) {
        case '/comdirect/auth/initiate':
          return Promise.resolve({ data: { attemptId: 'local-tan-attempt', method: 'P_TAN_PUSH', photoPng: null } })
        case '/comdirect/auth/complete':
          return Promise.resolve({ data: {
            attemptId: 'local-depot-selection',
            depots: [{ depotId: 'depot-a', depotDisplayId: '0000001' }, { depotId: 'depot-b', depotDisplayId: '0000002' }],
            selectedDepots: [],
          } })
        case '/comdirect/depots':
          get.mockResolvedValue({ data: { ...disconnected, status: 'ACTIVE' } })
          return Promise.resolve({ data: { ...disconnected, status: 'ACTIVE' } })
        default:
          throw new Error('Unexpected request')
      }
    })
    const connected = vi.fn()
    const client = showPanel(connected)
    fireEvent.change(await screen.findByLabelText('sync.comdirect.clientId'), { target: { value: 'synthetic-client' } })
    fireEvent.change(screen.getByLabelText('sync.comdirect.clientSecret'), { target: { value: 'synthetic-secret' } })
    fireEvent.change(screen.getByLabelText('sync.comdirect.accessNumber'), { target: { value: '00000000' } })
    const pin = screen.getByLabelText('sync.comdirect.pin')
    fireEvent.change(pin, { target: { value: '000000' } })
    fireEvent.click(screen.getByRole('button', { name: 'sync.comdirect.connect' }))
    const confirm = await screen.findByRole('button', { name: 'sync.comdirect.confirm' })
    expect(post).toHaveBeenCalledTimes(1)
    expect(pin).toHaveValue('')
    expect(client.getMutationCache().getAll()).toHaveLength(0)
    fireEvent.click(confirm)
    const importButton = await screen.findByRole('button', { name: 'sync.comdirect.importDepots' })
    expect(importButton).toBeDisabled()
    fireEvent.click(screen.getByRole('checkbox', { name: '0000002' }))
    fireEvent.click(importButton)
    await waitFor(() => expect(connected).toHaveBeenCalledOnce())
    expect(post).toHaveBeenLastCalledWith('/comdirect/depots', {
      attemptId: 'local-depot-selection', depotIds: ['depot-b'],
    })
    expect(await screen.findByRole('button', { name: 'sync.comdirect.refresh' })).toBeVisible()
  })

  it('offers reauthorization when refresh discovers an expired session', async () => {
    get.mockResolvedValue({ data: { ...disconnected, status: 'ACTIVE' } })
    post.mockImplementation(() => {
      get.mockResolvedValue({ data: { ...disconnected, status: 'REAUTH_REQUIRED', lastError: 'SESSION_EXPIRED' } })
      return Promise.reject({ response: { data: { code: 'SESSION_EXPIRED' } } })
    })
    showPanel()
    fireEvent.click(await screen.findByRole('button', { name: 'sync.comdirect.refresh' }))
    expect(await screen.findByRole('button', { name: 'sync.comdirect.reauthorize' })).toBeVisible()
    expect(screen.getByRole('alert')).toHaveTextContent('sync.comdirect.errors.expired')
  })
})
