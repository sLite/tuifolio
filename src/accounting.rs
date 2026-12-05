use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use crate::model::{Asset, AssetKind, Id, Portfolio, Price, StoreData};

mod basis;
mod spending;

use spending::recorded_net_spending;

#[derive(Debug, Clone)]
pub struct HoldingRow {
    pub portfolio_id: Id,
    pub asset_id: Id,
    pub portfolio: String,
    pub symbol: String,
    pub name: String,
    pub kind: AssetKind,
    pub quantity: Decimal,
    pub value: Option<Decimal>,
    pub recorded_net_spending: Option<Decimal>,
    pub remaining_cost_basis: Option<Decimal>,
    pub realized_pnl: Option<Decimal>,
    pub unrealized_pnl: Option<Decimal>,
    pub missing_valuation: bool,
}

#[derive(Debug, Clone)]
pub struct PortfolioRow {
    pub id: Id,
    pub name: String,
    pub assets: Decimal,
    pub liabilities: Decimal,
    pub net_value: Decimal,
    pub unrealized_pnl: Option<Decimal>,
    pub unrealized_cost: Decimal,
    pub unresolved: usize,
    pub unresolved_pnl: usize,
    pub realized_pnl: Option<Decimal>,
    pub realized_cost: Decimal,
    pub unresolved_realized_pnl: usize,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub base_currency: String,
    pub total_assets: Decimal,
    pub total_liabilities: Decimal,
    pub net_value: Decimal,
    pub total_unrealized_pnl: Option<Decimal>,
    pub total_unrealized_cost: Decimal,
    pub total_realized_pnl: Option<Decimal>,
    pub total_realized_cost: Decimal,
    pub unresolved_realized_pnl: usize,
    pub realized_returns: Vec<RealizedReturn>,
    pub unresolved_pnl: usize,
    pub portfolios: Vec<PortfolioRow>,
    pub holdings: Vec<HoldingRow>,
    pub negative_balances: Vec<HoldingRow>,
}

#[derive(Debug, Clone)]
pub struct RealizedReturn {
    pub portfolio_id: Id,
    pub asset_id: Id,
    pub portfolio: String,
    pub symbol: String,
    pub pnl: Option<Decimal>,
    pub cost: Option<Decimal>,
}

/// Aggregated PnL over the entries whose PnL is known, with the cost basis of
/// those same entries so the total can be expressed as a return percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PnlTotal {
    pnl: Option<Decimal>,
    cost: Decimal,
    unresolved: usize,
}

/// PnL as a percentage of the cost basis it was measured against. Unavailable
/// without a positive basis, e.g. for zero-cost staking rewards or gifts.
pub fn return_percent(pnl: Option<Decimal>, cost: Option<Decimal>) -> Option<Decimal> {
    let (pnl, cost) = pnl.zip(cost.filter(|cost| *cost > Decimal::ZERO))?;
    pnl.checked_mul(Decimal::ONE_HUNDRED)?.checked_div(cost)
}

pub fn build_report(data: &StoreData) -> Report {
    let base = data.config.selected_base_currency.clone();
    let asset_map = asset_map(data);
    let balances = balances(data);
    let latest_prices = latest_prices(data);
    let mut holdings = Vec::new();
    let positions = basis::replay(data, &base, &asset_map);
    let realized_returns: Vec<_> = positions
        .iter()
        .filter(|(_, p)| p.disposed)
        .map(|(&(portfolio_id, asset_id), p)| RealizedReturn {
            portfolio_id,
            asset_id,
            portfolio: portfolio_name(data, portfolio_id),
            symbol: asset_map[&asset_id].symbol.clone(),
            pnl: p.realized,
            cost: p.realized_cost,
        })
        .collect();

    for ((portfolio_id, asset_id), quantity) in balances {
        if quantity.is_zero() {
            continue;
        }
        let Some(asset) = asset_map.get(&asset_id) else {
            continue;
        };
        let value = value_in_base(data, asset, quantity, &base, &latest_prices, &asset_map);
        let recorded_net_spending =
            recorded_net_spending(data, portfolio_id, asset_id, &base, &asset_map);
        let remaining_cost_basis = positions
            .get(&(portfolio_id, asset_id))
            .and_then(|p| p.basis);
        let realized_pnl = positions
            .get(&(portfolio_id, asset_id))
            .filter(|p| p.disposed)
            .and_then(|p| p.realized);
        let unrealized_pnl = value
            .zip(remaining_cost_basis)
            .and_then(|(v, i)| v.checked_sub(i));
        holdings.push(HoldingRow {
            portfolio_id,
            asset_id,
            portfolio: portfolio_name(data, portfolio_id),
            symbol: asset.symbol.clone(),
            name: asset.name.clone(),
            kind: asset.kind,
            quantity,
            value,
            recorded_net_spending,
            remaining_cost_basis,
            realized_pnl,
            unrealized_pnl,
            missing_valuation: value.is_none(),
        });
    }

    holdings.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.symbol.cmp(&b.symbol)));
    let mut portfolios = portfolio_rows(data, &holdings);
    for portfolio in &mut portfolios {
        let realized = realized_total(
            realized_returns
                .iter()
                .filter(|r| r.portfolio_id == portfolio.id),
        );
        portfolio.realized_pnl = realized.pnl;
        portfolio.realized_cost = realized.cost;
        portfolio.unresolved_realized_pnl = realized.unresolved;
    }
    let realized = realized_total(realized_returns.iter());
    let total_assets = portfolios.iter().map(|p| p.assets).sum();
    let total_liabilities = portfolios.iter().map(|p| p.liabilities).sum();
    let net_value = total_assets - total_liabilities;
    let unrealized = pnl_total(holdings.iter());
    let negative_balances = holdings
        .iter()
        .filter(|h| h.kind != AssetKind::Liability && h.quantity < Decimal::ZERO)
        .cloned()
        .collect();

    Report {
        base_currency: base,
        total_assets,
        total_liabilities,
        net_value,
        total_unrealized_pnl: unrealized.pnl,
        total_unrealized_cost: unrealized.cost,
        total_realized_pnl: realized.pnl,
        total_realized_cost: realized.cost,
        unresolved_realized_pnl: realized.unresolved,
        realized_returns,
        unresolved_pnl: unrealized.unresolved,
        portfolios,
        holdings,
        negative_balances,
    }
}

fn asset_map(data: &StoreData) -> HashMap<Id, &Asset> {
    data.assets.iter().map(|asset| (asset.id, asset)).collect()
}

fn balances(data: &StoreData) -> BTreeMap<(Id, Id), Decimal> {
    let mut balances = BTreeMap::new();
    for entry in &data.ledger_entries {
        *balances
            .entry((entry.portfolio_id, entry.asset_id))
            .or_insert(Decimal::ZERO) += entry.quantity_delta;
    }
    balances
}

fn latest_prices(data: &StoreData) -> HashMap<(Id, String), &Price> {
    let mut prices = HashMap::new();
    for price in &data.prices {
        let key = (
            price.asset_id,
            crate::currencies::quote_unit(&price.currency).0,
        );
        let should_replace = prices
            .get(&key)
            .map(|current: &&Price| current.timestamp < price.timestamp)
            .unwrap_or(true);
        if should_replace {
            prices.insert(key, price);
        }
    }
    prices
}

fn prices_at(data: &StoreData, timestamp: DateTime<Utc>) -> HashMap<(Id, String), &Price> {
    let mut prices = HashMap::new();
    for price in data
        .prices
        .iter()
        .filter(|price| price.timestamp <= timestamp)
    {
        let key = (
            price.asset_id,
            crate::currencies::quote_unit(&price.currency).0,
        );
        let should_replace = prices
            .get(&key)
            .map(|current: &&Price| current.timestamp < price.timestamp)
            .unwrap_or(true);
        if should_replace {
            prices.insert(key, price);
        }
    }
    prices
}

fn value_in_base(
    data: &StoreData,
    asset: &Asset,
    quantity: Decimal,
    base: &str,
    prices: &HashMap<(Id, String), &Price>,
    assets: &HashMap<Id, &Asset>,
) -> Option<Decimal> {
    if currency_identity(data, asset, base) {
        return Some(quantity);
    }
    if let Some(currency) = &asset.valuation_currency {
        let rate = conversion_rate(currency, base, prices, assets)?;
        return quantity.checked_mul(rate);
    }
    if asset.kind == AssetKind::Fiat {
        return quantity.checked_mul(conversion_rate(
            &asset.symbol.to_ascii_uppercase(),
            base,
            prices,
            assets,
        )?);
    }
    let price = price_for_asset(asset.id, base, prices, assets)?;
    let rate = conversion_rate(&price.currency, base, prices, assets)?;
    let unit_price =
        crate::ledger::split_adjusted_price(data, asset.id, price.timestamp, price.price).ok()?;
    quantity.checked_mul(unit_price)?.checked_mul(rate)
}

fn price_for_asset<'a>(
    asset_id: Id,
    base: &str,
    prices: &'a HashMap<(Id, String), &Price>,
    assets: &HashMap<Id, &Asset>,
) -> Option<&'a Price> {
    prices
        .values()
        .copied()
        .filter(|price| price.asset_id == asset_id)
        .filter(|price| conversion_rate(&price.currency, base, prices, assets).is_some())
        .max_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| (a.currency == base).cmp(&(b.currency == base)))
                .then_with(|| a.currency.cmp(&b.currency))
        })
}

fn currency_identity(data: &StoreData, asset: &Asset, base: &str) -> bool {
    crate::currencies::currency_asset(data, base).is_some_and(|currency| currency.id == asset.id)
}

fn conversion_rate(
    from: &str,
    to: &str,
    prices: &HashMap<(Id, String), &Price>,
    assets: &HashMap<Id, &Asset>,
) -> Option<Decimal> {
    let (from, source_scale) = crate::currencies::quote_unit(from);
    let (to, target_scale) = crate::currencies::quote_unit(to);
    conversion_rate_canonical(&from, &to, prices, assets)?
        .checked_mul(source_scale)?
        .checked_div(target_scale)
        .filter(|rate| *rate > Decimal::ZERO)
}

fn conversion_rate_canonical(
    from: &str,
    to: &str,
    prices: &HashMap<(Id, String), &Price>,
    assets: &HashMap<Id, &Asset>,
) -> Option<Decimal> {
    if from == to {
        return Some(Decimal::ONE);
    }
    if let Some(rate) = fiat_rate(from, to, prices, assets) {
        return Some(rate);
    }
    if let Some(crypto) = crypto_asset(from, assets) {
        let crypto_usd = prices.get(&(crypto.id, "USD".to_string()))?.price;
        let usd_to_target = if to == "USD" {
            Decimal::ONE
        } else {
            fiat_rate("USD", to, prices, assets)?
        };
        if crypto_usd <= Decimal::ZERO {
            return None;
        }
        return crypto_usd
            .checked_mul(usd_to_target)
            .filter(|rate| *rate > Decimal::ZERO);
    }
    if let Some(crypto) = crypto_asset(to, assets) {
        let from_usd = if from == "USD" {
            Decimal::ONE
        } else {
            fiat_rate(from, "USD", prices, assets)?
        };
        let crypto_usd = prices.get(&(crypto.id, "USD".to_string()))?.price;
        if crypto_usd <= Decimal::ZERO {
            return None;
        }
        return from_usd
            .checked_div(crypto_usd)
            .filter(|rate| *rate > Decimal::ZERO);
    }
    None
}

fn fiat_rate(
    from: &str,
    to: &str,
    prices: &HashMap<(Id, String), &Price>,
    assets: &HashMap<Id, &Asset>,
) -> Option<Decimal> {
    if from == to {
        return Some(Decimal::ONE);
    }
    let from_asset =
        unique_currency_asset(from, assets).filter(|asset| asset.kind == AssetKind::Fiat);
    if let Some(from_asset) = from_asset
        && let Some(price) = prices.get(&(from_asset.id, to.to_string()))
        && price.price > Decimal::ZERO
    {
        return price
            .price
            .checked_mul(crate::currencies::quote_unit(&price.currency).1)
            .filter(|rate| *rate > Decimal::ZERO);
    }
    let to_asset =
        unique_currency_asset(to, assets).filter(|asset| asset.kind == AssetKind::Fiat)?;
    prices
        .get(&(to_asset.id, from.to_string()))
        .filter(|price| price.price > Decimal::ZERO)
        .and_then(|price| {
            price
                .price
                .checked_mul(crate::currencies::quote_unit(&price.currency).1)
        })
        .and_then(|rate| Decimal::ONE.checked_div(rate))
        .filter(|rate| *rate > Decimal::ZERO)
}

fn crypto_asset<'a>(symbol: &str, assets: &'a HashMap<Id, &Asset>) -> Option<&'a Asset> {
    unique_currency_asset(symbol, assets).filter(|asset| asset.kind == AssetKind::Crypto)
}

fn unique_currency_asset<'a>(symbol: &str, assets: &'a HashMap<Id, &Asset>) -> Option<&'a Asset> {
    crate::currencies::currency_asset_from(assets.values().copied(), symbol)
}

fn portfolio_rows(data: &StoreData, holdings: &[HoldingRow]) -> Vec<PortfolioRow> {
    data.portfolios
        .iter()
        .map(|portfolio| portfolio_row(portfolio, holdings))
        .collect()
}

fn portfolio_row(portfolio: &Portfolio, holdings: &[HoldingRow]) -> PortfolioRow {
    let rows = holdings
        .iter()
        .filter(|holding| holding.portfolio_id == portfolio.id);
    let assets = rows
        .clone()
        .filter(|holding| holding.kind != AssetKind::Liability)
        .filter_map(|holding| holding.value)
        .sum();
    let liabilities = rows
        .clone()
        .filter(|holding| holding.kind == AssetKind::Liability)
        .filter_map(|holding| holding.value)
        .sum();
    let unrealized = pnl_total(rows.clone());
    PortfolioRow {
        id: portfolio.id,
        name: portfolio.name.clone(),
        assets,
        liabilities,
        net_value: assets - liabilities,
        unrealized_pnl: unrealized.pnl,
        unrealized_cost: unrealized.cost,
        unresolved: rows.filter(|holding| holding.missing_valuation).count(),
        unresolved_pnl: unrealized.unresolved,
        realized_pnl: Some(Decimal::ZERO),
        realized_cost: Decimal::ZERO,
        unresolved_realized_pnl: 0,
    }
}

fn realized_total<'a>(returns: impl Iterator<Item = &'a RealizedReturn>) -> PnlTotal {
    let mut total = Some(Decimal::ZERO);
    let mut cost = Decimal::ZERO;
    let mut known = false;
    let mut missing = 0;
    for realized in returns {
        if let Some(pnl) = realized.pnl {
            known = true;
            total = total.and_then(|t| t.checked_add(pnl));
            // Known realized PnL implies every disposal had an allocated basis.
            cost += realized.cost.unwrap_or_default();
        } else {
            missing += 1;
        }
    }
    PnlTotal {
        pnl: if known || missing == 0 { total } else { None },
        cost,
        unresolved: missing,
    }
}

fn portfolio_name(data: &StoreData, id: Id) -> String {
    data.portfolios
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.name.clone())
        .unwrap_or_default()
}

fn pnl_total<'a>(holdings: impl Iterator<Item = &'a HoldingRow>) -> PnlTotal {
    let mut total = Decimal::ZERO;
    let mut cost = Decimal::ZERO;
    let mut known = false;
    let mut unresolved = 0;
    for holding in holdings {
        if let Some(pnl) = holding.unrealized_pnl {
            total += pnl;
            // Known unrealized PnL implies a known remaining basis.
            cost += holding.remaining_cost_basis.unwrap_or_default();
            known = true;
        } else if !matches!(holding.kind, AssetKind::Fiat | AssetKind::Liability) {
            // Cash and debt do not require acquisition basis for this investment metric.
            unresolved += 1;
        }
    }
    PnlTotal {
        pnl: (known || unresolved == 0).then_some(total),
        cost,
        unresolved,
    }
}
