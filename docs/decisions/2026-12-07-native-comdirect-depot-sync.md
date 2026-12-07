# Native comdirect depot synchronization

Date 2026-12-07 · Proposed

Comdirect publishes an OAuth2 and Session-TAN API that exposes depots, positions and brokerage transactions. Picsou already imports the bank's cash accounts with Enable Banking. A separate brokerage connection can supply securities without creating a second settlement balance.

Use a concrete Rust HTTP client against the fixed comdirect origin. Reuse the shared portfolio writer, `BROKERAGE` account type, decimal pricing and ledger snapshots. Connect and reconnect through existing member-scoped routes, with TAN attempts bound to one member and usable once. Keep only the authorized short-lived access token, encrypted as with other connectors. Check the recorded connection revision inside the write transaction so a stale request cannot overwrite a disconnect, reconnect, or newer refresh.

Shared sidecar session state is tailored to sidecar jobs and their contracts. A small comdirect connection table stores the depot selection, authorization expiry and update revision in both database engines. Stable `comdirect_` account IDs preserve history. The provider position metadata is stored per account independently of credentials.

The Rust crate [comdirect-rest-api 0.2.1](https://docs.rs/crate/comdirect-rest-api/0.2.1) corroborates the API and has its own refresh worker, retry behavior and error payloads. A small adapter reuses Picsou's existing dependencies and keeps authentication retries, redirects, and sensitive response handling under its control. A browser sidecar would add deployment overhead for the documented HTTP flow.

The public [April 2020 specification](https://kunde.comdirect.de/cms/media/comdirect_REST_API_Dokumentation.pdf) documents paging metadata for these reads without specifying continuation. Reject inconsistent counts and preserve the prior snapshot. It also documents transaction identifiers, buy/sell and transfer types and a generic other type. A follow-up should verify the live retention window, pagination and completeness of distributions, fees and taxes before implementing ledger reconciliation. No historical transactions are inferred. Scheduled synchronization would require separate evidence on lifetime, token rotation, shutdown behavior and the security implications of keeping brokerage-write-capable tokens alive.
