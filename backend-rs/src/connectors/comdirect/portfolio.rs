use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::client::{Amount, Depot, Error, Position, Positions, Price};
use crate::AppState;
use crate::ledger::model::{HoldingDraft, normalize_isin};
use crate::ledger::prices::PriceNeeds;
use crate::ledger::providers::COMDIRECT_UNQUOTED_PREFIX;

pub(super) struct Import {
    pub depot: Depot,
    pub holdings: Vec<HoldingDraft>,
    pub metadata: Vec<PositionSource>,
    pub value: Decimal,
    pub invested: Decimal,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PositionSource {
    position_id: String,
    instrument_id: Option<String>,
    wkn: Option<String>,
    quantity_unit: String,
    ticker: String,
    price: Option<Price>,
    current_value: Option<Amount>,
    purchase_value: Option<Amount>,
}

struct Holding {
    draft: HoldingDraft,
    cost: Option<Decimal>,
}

fn checked(value: Option<Decimal>) -> Result<Decimal, Error> {
    value.ok_or(Error::InvalidResponse)
}

fn currency(unit: &str) -> bool {
    unit.len() == 3 && !unit.starts_with("XX") && unit.bytes().all(|b| b.is_ascii_uppercase())
}

fn price_date(stamp: Option<&str>) -> Result<Option<NaiveDate>, Error> {
    stamp
        .map(|stamp| {
            // The API emits offsets like +01 as well as +01:00. Preserve its local market date.
            let with_minutes;
            let stamp = if stamp.len() == 22 && matches!(stamp.as_bytes()[19], b'+' | b'-') {
                with_minutes = format!("{stamp}:00");
                &with_minutes
            } else {
                stamp
            };
            DateTime::parse_from_rfc3339(stamp)
                .map(|date| date.date_naive())
                .map_err(|_| Error::InvalidResponse)
        })
        .transpose()
}

async fn rates(state: &AppState, portfolios: &[(Depot, Positions)]) -> BTreeMap<String, Decimal> {
    let mut needs = PriceNeeds::default();
    let mut currencies = BTreeSet::new();
    for (_, positions) in portfolios {
        let totals = positions
            .aggregate
            .iter()
            .flat_map(|a| [&a.current_value, &a.purchase_value].into_iter().flatten());
        let lines = positions
            .lines
            .iter()
            .filter(|p| !p.quantity.value.is_zero())
            .flat_map(|p| {
                p.current_value
                    .iter()
                    .chain(&p.purchase_value)
                    .chain(p.current_price.iter().map(|p| &p.price))
            });
        for amount in totals.chain(lines) {
            if currency(&amount.unit) && !amount.value.is_zero() {
                currencies.insert(amount.unit.clone());
                needs.currency(&amount.unit);
            }
        }
        for position in &positions.lines {
            if position.quantity.unit == "XXX"
                && position.current_value.is_none()
                && position.current_price.is_none()
            {
                needs.isin(position.instrument.as_ref().and_then(|i| i.isin.as_deref()));
            }
        }
    }
    state
        .ledger
        .prices
        .prefetch(&needs, state.clock.today())
        .await;
    let mut rates = BTreeMap::from([("EUR".to_owned(), Decimal::ONE)]);
    for currency in currencies {
        if let Some(rate) = state
            .ledger
            .prices
            .fx_rate_eur(&currency)
            .await
            .filter(|v| *v > Decimal::ZERO)
        {
            rates.insert(currency, rate);
        }
    }
    rates
}

fn eur(amount: &Amount, rates: &BTreeMap<String, Decimal>) -> Result<Decimal, Error> {
    if !currency(&amount.unit) {
        return Err(Error::InvalidResponse);
    }
    if amount.value.is_zero() {
        return Ok(Decimal::ZERO);
    }
    let rate = rates.get(&amount.unit).ok_or(Error::Incomplete)?;
    checked(amount.value.checked_mul(*rate))
}

fn source_ticker(p: &Position, isin: Option<&str>, wkn: Option<&str>) -> String {
    if let Some(isin) = isin.filter(|_| p.quantity.unit == "XXX") {
        return isin.to_owned();
    }
    if let Some(isin) = isin {
        return format!("{COMDIRECT_UNQUOTED_PREFIX}{isin}");
    }
    if let Some(wkn) = wkn {
        return format!("{COMDIRECT_UNQUOTED_PREFIX}{wkn}");
    }
    let id = p
        .instrument
        .as_ref()
        .and_then(|i| i.instrument_id.as_deref())
        .unwrap_or(&p.position_id);
    let digest = hex::encode_upper(Sha256::digest(id.as_bytes()));
    format!("{COMDIRECT_UNQUOTED_PREFIX}{}", &digest[..20])
}

async fn map_position(
    state: &AppState,
    position: Position,
    rates: &BTreeMap<String, Decimal>,
    now: DateTime<Utc>,
) -> Result<(Holding, PositionSource), Error> {
    let quantity = position.quantity.value;
    let unit = position.quantity.unit.as_str();
    if !matches!(unit, "XXX" | "XXC") && !currency(unit) {
        return Err(Error::InvalidResponse);
    }
    let instrument = position.instrument.as_ref();
    let isin = normalize_isin(instrument.and_then(|i| i.isin.as_deref()));
    let wkn = position
        .wkn
        .as_deref()
        .or_else(|| instrument.and_then(|i| i.wkn.as_deref()))
        .map(str::to_ascii_uppercase)
        .filter(|v| v.len() == 6 && v.bytes().all(|b| b.is_ascii_alphanumeric()));
    let ticker = source_ticker(&position, isin.as_deref(), wkn.as_deref());
    let name = instrument
        .and_then(|i| i.name.as_ref())
        .map(|name| name.chars().take(100).collect());
    let price = position.current_price.as_ref();
    let price_stamp = price.and_then(|p| p.price_date_time.as_deref());
    let date = price_date(price_stamp)?;
    let own_price = price.map(|p| &p.price).filter(|p| currency(&p.unit));
    let value = match (&position.current_value, own_price, unit) {
        (Some(value), _, _) => Some(eur(value, rates)?),
        (None, Some(price), "XXX") => Some(checked(quantity.checked_mul(eur(price, rates)?))?),
        _ => None,
    };
    let value = if value.is_none()
        && unit == "XXX"
        && let Some(isin) = &isin
    {
        let quotes = state
            .ledger
            .prices
            .isin_quotes(&BTreeSet::from([isin.clone()]), state.clock.today())
            .await;
        quotes
            .get(isin)
            .map(|quote| checked(quote.price.checked_mul(quantity)))
            .transpose()?
    } else {
        value
    };
    let cost = position
        .purchase_value
        .as_ref()
        .map(|a| eur(a, rates))
        .transpose()?;
    let draft = HoldingDraft {
        ticker: ticker.clone(),
        name,
        quantity,
        current_price: own_price.map(|p| p.value),
        quote_currency: own_price.map(|p| p.unit.clone()),
        provider_value_eur: value,
        provider_price_date: date,
        last_synced_at: Some(now),
        isin,
        ..Default::default()
    };
    let metadata = PositionSource {
        position_id: position.position_id,
        instrument_id: position.instrument.and_then(|i| i.instrument_id),
        wkn,
        quantity_unit: position.quantity.unit,
        ticker,
        price: position.current_price,
        current_value: position.current_value,
        purchase_value: position.purchase_value,
    };
    Ok((Holding { draft, cost }, metadata))
}

fn both_sum(a: Option<Decimal>, b: Option<Decimal>) -> Result<Option<Decimal>, Error> {
    a.zip(b).map(|(a, b)| checked(a.checked_add(b))).transpose()
}

fn merge(old: &mut Holding, new: Holding) -> Result<(), Error> {
    let a = &mut old.draft;
    let b = new.draft;
    let total = checked(a.quantity.checked_add(b.quantity))?;
    if total.is_zero() || a.quantity.is_sign_negative() != b.quantity.is_sign_negative() {
        return Err(Error::Incomplete);
    }
    a.current_price = if a.quote_currency == b.quote_currency {
        a.current_price
            .zip(b.current_price)
            .map(|(first, second)| {
                let buy = checked(first.checked_mul(a.quantity))?;
                let next = checked(second.checked_mul(b.quantity))?;
                checked(checked(buy.checked_add(next))?.checked_div(total))
            })
            .transpose()?
    } else {
        None
    };
    a.quote_currency = a.current_price.and(a.quote_currency.take());
    a.quantity = total;
    a.provider_value_eur = both_sum(a.provider_value_eur, b.provider_value_eur)?;
    a.provider_price_date = a
        .provider_price_date
        .zip(b.provider_price_date)
        .map(|(a, b)| a.min(b));
    old.cost = both_sum(old.cost, new.cost)?;
    Ok(())
}

pub(super) async fn prepare(
    state: &AppState,
    raw: Vec<(Depot, Positions)>,
    now: DateTime<Utc>,
) -> Result<Vec<Import>, Error> {
    let rates = rates(state, &raw).await;
    let mut result = Vec::new();
    for (depot, positions) in raw {
        let mut holdings = BTreeMap::<String, Holding>::new();
        let mut metadata = Vec::new();
        let mut units = BTreeMap::new();
        let mut value = Some(Decimal::ZERO);
        let mut known_costs = Decimal::ZERO;
        for position in positions
            .lines
            .into_iter()
            .filter(|p| !p.quantity.value.is_zero())
        {
            let (holding, source) = map_position(state, position, &rates, now).await?;
            value = both_sum(value, holding.draft.provider_value_eur)?;
            known_costs = checked(known_costs.checked_add(holding.cost.unwrap_or_default()))?;
            let entry = units.insert(holding.draft.ticker.clone(), source.quantity_unit.clone());
            if entry.is_some_and(|unit| unit != source.quantity_unit) {
                return Err(Error::Incomplete);
            }
            metadata.push(source);
            match holdings.entry(holding.draft.ticker.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(holding);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    merge(slot.get_mut(), holding)?
                }
            }
        }
        let aggregate_value = positions
            .aggregate
            .as_ref()
            .and_then(|a| a.current_value.as_ref())
            .map(|a| eur(a, &rates))
            .transpose()?;
        if metadata.is_empty() && aggregate_value.is_some_and(|v| !v.is_zero()) {
            return Err(Error::Incomplete);
        }
        let value = aggregate_value.or(value).ok_or(Error::Incomplete)?;
        let invested = positions
            .aggregate
            .as_ref()
            .and_then(|a| a.purchase_value.as_ref())
            .map(|a| eur(a, &rates))
            .transpose()?
            .unwrap_or(known_costs);
        let holdings = holdings
            .into_values()
            .map(|h| {
                let mut draft = h.draft;
                draft.average_buy_in = h
                    .cost
                    .map(|cost| checked(cost.checked_div(draft.quantity)))
                    .transpose()?;
                draft.provider_pnl_eur = draft
                    .provider_value_eur
                    .zip(h.cost)
                    .map(|(v, c)| checked(v.checked_sub(c)))
                    .transpose()?;
                Ok(draft)
            })
            .collect::<Result<_, Error>>()?;
        result.push(Import {
            depot,
            holdings,
            metadata,
            value,
            invested,
        });
    }
    Ok(result)
}
