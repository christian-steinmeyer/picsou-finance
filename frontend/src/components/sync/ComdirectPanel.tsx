import { useId, useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  useComdirectAuthorization,
  useComdirectStatus,
  useDisconnectComdirect,
  useSelectComdirectDepots,
  useSyncComdirect,
} from '@/features/sync/hooks'
import { getErrorCode, getErrorStatus } from '@/lib/errors'
import { formatDateTime } from '@/lib/utils'
import type { ComdirectDepotSelection, ComdirectTanChallenge } from '@/types/api'

const REGISTRATION = 'https://www.comdirect.de/cms/kontakt-zugaenge-api.html'
const fields = ['clientId', 'clientSecret', 'accessNumber', 'pin'] as const
const errorKeys: Record<string, string> = {
  INVALID_CREDENTIALS: 'invalidCredentials',
  SESSION_EXPIRED: 'expired',
  TAN_REJECTED: 'tanRejected',
  MFA_TYPE_UNSUPPORTED: 'unsupportedTan',
  RATE_LIMITED: 'rateLimited',
  PORTFOLIO_INCOMPLETE: 'incomplete',
  SELECTION_CHANGED: 'selectionChanged',
  UPSTREAM_UNAVAILABLE: 'unavailable',
}

type Flow = { step: 'tan'; challenge: ComdirectTanChallenge }
  | { step: 'select'; discovery: ComdirectDepotSelection }

export function ComdirectPanel({ onConnected }: { onConnected?: () => void } = {}) {
  const { t } = useTranslation()
  const id = useId()
  const [flow, setFlow] = useState<Flow | null>(null)
  const [selected, setSelected] = useState<string[]>([])
  const [configure, setConfigure] = useState(false)
  const [authorizing, setAuthorizing] = useState(false)
  const [error, setError] = useState<string>()
  const status = useComdirectStatus()
  const authorization = useComdirectAuthorization()
  const selection = useSelectComdirectDepots()
  const sync = useSyncComdirect()
  const disconnect = useDisconnectComdirect()
  const active = status.data?.status === 'ACTIVE'
  const expired = status.data?.status === 'REAUTH_REQUIRED'
  const pending = authorizing || selection.isPending || sync.isPending || disconnect.isPending

  function report(err: unknown) {
    setError(getErrorCode(err) ?? (getErrorStatus(err) === 429 ? 'RATE_LIMITED' : 'UNKNOWN'))
  }

  async function initiate(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = event.currentTarget
    const values = new FormData(form)
    form.reset()
    setAuthorizing(true)
    setError(undefined)
    try {
      const challenge = await authorization.initiate({
        clientId: String(values.get('clientId')).trim(),
        clientSecret: String(values.get('clientSecret')).trim(),
        accessNumber: String(values.get('accessNumber')),
        pin: String(values.get('pin')),
      })
      setFlow({ step: 'tan', challenge })
    } catch (err) {
      report(err)
    } finally {
      setAuthorizing(false)
    }
  }

  async function complete(event: FormEvent<HTMLFormElement>, challenge: ComdirectTanChallenge) {
    event.preventDefault()
    const form = event.currentTarget
    const code = new FormData(form).get('code')
    form.reset()
    setAuthorizing(true)
    setError(undefined)
    try {
      const discovery = await authorization.complete(challenge.attemptId, typeof code === 'string' ? code : undefined)
      setSelected(discovery.depots.filter((depot) => discovery.selectedDepots.includes(depot.depotId))
        .map((depot) => depot.depotId))
      setFlow({ step: 'select', discovery })
    } catch (err) {
      setFlow(null)
      report(err)
    } finally {
      setAuthorizing(false)
    }
  }

  function cancel() {
    setFlow(null)
    setConfigure(false)
    setError(undefined)
  }

  const lastError = error ?? (active ? status.data?.lastError : undefined)
  if (status.isLoading) return <p className="text-sm text-muted-foreground">{t('common.loading')}</p>

  return (
    <Card size="sm">
      <CardContent className="space-y-4">
        <p className="text-sm text-muted-foreground">{t('sync.comdirect.description')}</p>
        <div className="flex flex-wrap items-center gap-3">
          <Badge variant="outline">
            {t(active ? 'sync.comdirect.active' : expired ? 'sync.comdirect.expired' : 'sync.comdirect.disconnected')}
          </Badge>
          {status.data?.lastSyncedAt && (
            <p className="text-sm text-muted-foreground">
              {t('sync.comdirect.lastSync', { date: formatDateTime(status.data.lastSyncedAt) })}
            </p>
          )}
        </div>
        {(lastError || status.isError) && (
          <p role="alert" className="text-sm text-destructive">
            {t(`sync.comdirect.errors.${errorKeys[lastError ?? ''] ?? 'unexpected'}`)}
          </p>
        )}
        {flow?.step === 'tan' ? (
          <form onSubmit={(event) => void complete(event, flow.challenge)} className="space-y-3">
            <p className="text-sm text-muted-foreground">
              {t(`sync.comdirect.tan.${flow.challenge.method}`)}
            </p>
            {flow.challenge.photoPng && (
              <img src={`data:image/png;base64,${flow.challenge.photoPng}`} alt={t('sync.comdirect.photoAlt')} />
            )}
            {flow.challenge.method !== 'P_TAN_PUSH' && (
              <div className="space-y-2">
                <Label htmlFor={`${id}-code`}>{t('sync.comdirect.code')}</Label>
                <Input id={`${id}-code`} name="code" inputMode="numeric" autoComplete="one-time-code" pattern="[0-9]{6}" maxLength={6} required />
              </div>
            )}
            <div className="flex flex-wrap gap-2">
              <Button type="submit" disabled={pending}>{t('sync.comdirect.confirm')}</Button>
              <Button type="button" variant="outline" disabled={pending} onClick={cancel}>{t('common.cancel')}</Button>
            </div>
          </form>
        ) : flow?.step === 'select' ? (
          <fieldset className="space-y-3" disabled={pending}>
            <legend className="text-sm font-medium">{t('sync.comdirect.chooseDepots')}</legend>
            <p className="text-sm text-muted-foreground">
              {t(flow.discovery.depots.length ? 'sync.comdirect.selectionHint' : 'sync.comdirect.noDepots')}
            </p>
            {flow.discovery.depots.map((depot, index) => {
              const inputId = `${id}-depot-${index}`
              return (
                <div key={depot.depotId} className="flex items-center gap-2">
                  <Checkbox id={inputId} checked={selected.includes(depot.depotId)}
                    onCheckedChange={(checked) => setSelected((previous) => checked === true
                      ? [...previous, depot.depotId]
                      : previous.filter((value) => value !== depot.depotId))} />
                  <Label htmlFor={inputId}>{t('sync.comdirect.depot', { number: depot.depotDisplayId })}</Label>
                </div>
              )
            })}
            <div className="flex flex-wrap gap-2">
              <Button type="button" disabled={pending || !selected.length} onClick={() => {
                setError(undefined)
                selection.mutate({ attemptId: flow.discovery.attemptId, depotIds: selected }, {
                  onSuccess: () => { cancel(); onConnected?.() },
                  onError: (err) => {
                    if (['SESSION_EXPIRED', 'SELECTION_CHANGED'].includes(getErrorCode(err) ?? '')) setFlow(null)
                    report(err)
                  },
                })
              }}>{t('sync.comdirect.importDepots')}</Button>
              <Button type="button" variant="outline" disabled={pending} onClick={cancel}>{t('common.cancel')}</Button>
            </div>
          </fieldset>
        ) : active && !configure ? (
          <div className="flex flex-wrap gap-2">
            <Button type="button" disabled={pending} onClick={() => {
              setError(undefined)
              sync.mutate(undefined, { onError: report })
            }}>{t('sync.comdirect.refresh')}</Button>
            <Button type="button" variant="outline" disabled={pending} onClick={() => setConfigure(true)}>
              {t('sync.comdirect.changeDepots')}
            </Button>
            <Button type="button" variant="ghost" disabled={pending} onClick={() => {
              setError(undefined)
              disconnect.mutate(undefined, { onError: report })
            }}>{t('sync.comdirect.disconnect')}</Button>
          </div>
        ) : (
          <form className="space-y-3" onSubmit={(event) => void initiate(event)}>
            <p className="text-sm text-muted-foreground">
              {t('sync.comdirect.credentialsHint')}{' '}
              <a className="underline" href={REGISTRATION} target="_blank" rel="noreferrer">
                {t('sync.comdirect.registration')}
              </a>
            </p>
            <fieldset disabled={pending} className="grid gap-3 sm:grid-cols-2">
              {fields.map((field) => {
                const secret = field === 'clientSecret' || field === 'pin'
                const digits = field === 'accessNumber' ? 8 : field === 'pin' ? 6 : undefined
                return (
                  <div key={field} className="space-y-2">
                    <Label htmlFor={`${id}-${field}`}>{t(`sync.comdirect.${field}`)}</Label>
                    <Input id={`${id}-${field}`} name={field} type={secret ? 'password' : 'text'}
                      inputMode={digits ? 'numeric' : undefined} pattern={digits ? `[0-9]{${digits}}` : undefined}
                      maxLength={digits ?? 512} autoComplete={secret ? 'new-password' : 'off'} required />
                  </div>
                )
              })}
            </fieldset>
            <div className="flex flex-wrap gap-2">
              <Button type="submit" disabled={pending || status.isError}>
                {t(expired || configure ? 'sync.comdirect.reauthorize' : 'sync.comdirect.connect')}
              </Button>
              {configure && <Button type="button" variant="outline" disabled={pending} onClick={cancel}>{t('common.cancel')}</Button>}
            </div>
          </form>
        )}
      </CardContent>
    </Card>
  )
}
