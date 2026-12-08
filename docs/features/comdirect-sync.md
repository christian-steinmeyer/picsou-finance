# comdirect securities depots

Connect comdirect in **Sync → Investing** or **Add account → Investing** to bring securities holdings into Picsou. This connection reads brokerage depots. Keep your comdirect checking, savings, and settlement accounts connected through Enable Banking. Settlement balances are excluded from the depot import so the same cash cannot be counted twice.

## Connect or refresh

1. Sign in to your comdirect account and use the [REST API registration page](https://www.comdirect.de/cms/kontakt-zugaenge-api.html) to register an application and get its client ID and client secret. The registration page requires a comdirect sign-in. Contact comdirect if your account does not show REST API registration.
2. In Picsou, enter the client ID, client secret, eight-digit comdirect access number and six-digit online banking PIN. Approve the photoTAN push in the comdirect app and confirm in Picsou, or enter the TAN from your photoTAN reader or mobile TAN message when prompted.
3. Select the depots you want to import. **Refresh holdings** updates the selected depots while the access token is valid. **Change selected depots** starts a fresh authorization. Previously imported depots keep their balances and history when deselected and stop receiving updates. Use the existing account visibility controls if you want to exclude an old depot from net worth.
4. When authorization expires, select **Reauthorize** and approve a new TAN. The prior selection is offered again. **Disconnect** removes local authorization and keeps the imported financial data.

The flow uses the same in-process Rust backend on Desktop, Docker with PostgreSQL, and Docker with SQLite. It requires HTTPS egress to `api.comdirect.de`. It uses Picsou's regular encrypted credential storage and needs no connector sidecar, database configuration, provider environment variables, or browser callback. If serving requests through multiple backend processes, keep the interactive requests on the same instance because the pending TAN and depot selection are held in memory.

## Valuation and sync behavior

Picsou imports the quantity, ISIN when supplied, currency, price and valuation, and retains WKN, provider position and instrument IDs for reconciliation. It combines lots for the same instrument, including fractional shares. It uses existing FX and ISIN pricing when applicable and the provider's euro value as a fallback. Percent-quoted instruments use the bank's reported line values. A depot total from comdirect can cover an unpriced line, which is shown without a value in the portfolio. When a reliable total is unavailable, the import keeps the previous successful snapshot. A confirmed empty depot clears the current holdings and records a zero balance.

Each successful refresh writes a daily snapshot. Earlier dates and account ownership and visibility are preserved. A refresh updates all selected depots together after they have all been retrieved and validated. Depot selection and manual refresh preserve the external account identity across reconnects. A missing depot, interrupted request or incomplete response cannot clear the last good holdings. Transaction history is outside this release.

comdirect documents typical access-token validity of about ten minutes. The connector uses the lifetime the bank advertises, capped at ten minutes with a five-second safety margin. Refreshing after that window requires new authorization. Daily scheduled sync skips comdirect. The bank documents a rotating refresh flow without stating the refresh-token lifespan. [REST API specification, sections 2–3 and 5](https://kunde.comdirect.de/cms/media/comdirect_REST_API_Dokumentation.pdf)

## Troubleshooting

- If the PIN or TAN is rejected, check the credentials and app approval before starting again. The bank can lock online banking after repeated wrong PINs, TANs, or unconfirmed challenges. Picsou limits authentication attempts and sends each challenge request once.
- If comdirect limits requests, wait before refreshing. If a depot is missing, reauthorize and review the selection. If Picsou reports an incomplete portfolio, the last successful import remains visible. Retry once comdirect is available.
- If the session has expired or authorization was revoked, reauthorize through the same provider panel. Do not send PINs, TANs, tokens, account numbers, screenshots or raw provider responses in a bug report.

## Security

Picsou implements reads of depots and positions plus the OAuth and TAN operations needed to authorize them. Comdirect's documented token scope includes `BROKERAGE_RW`. The connector's read-only boundary is enforced by Picsou. Client credentials and TANs are used only during interactive authorization. Only the short-lived access token and its request correlation ID are saved, encrypted with Picsou's AES-256-GCM storage. The connector discards refresh tokens and ends local authorization on disconnect. Keep Picsou's encryption key with any database backup, and use the existing HTTPS deployment guidance when exposing Picsou over a network.
