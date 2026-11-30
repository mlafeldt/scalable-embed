//! Fetches the portfolio in one query and maps it to the screen model.

use scalable_embed::{BrokerIds, Client, Timeframe, decimal};
use serde::Deserialize;
use serde_json::json;

use super::model::{Holding, PerTimeframe, Portfolio, TIMEFRAMES, TimeframeChoice};

/// Everything the screen shows, in one request: upstream's overview and
/// holdings queries trimmed to the fields used here, plus each security's
/// performances, which upstream only fetches per security in `broker quote`.
/// Both per-timeframe lists alias their number to `value`, to share a type.
const PORTFOLIO_QUERY: &str = r#"
query BrokerPortfolio($accountId: ID!, $portfolioId: ID!) {
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      valuation(includeYearToDate: true) {
        valuation
        timeWeightedReturnByTimeframe {
          timeframe
          value: simpleAbsoluteReturn
        }
      }
      inventory {
        items {
          isin
          name
          portfolioIsinPerformance {
            valuation
          }
          quoteTick(source: CONSOLIDATED, includeYearToDate: true) {
            midPrice
            performancesByTimeframe {
              timeframe
              value: performance
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Deserialize)]
struct Data {
    account: Account,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    broker_portfolio: BrokerPortfolio,
}

#[derive(Deserialize)]
struct BrokerPortfolio {
    valuation: Valuation,
    inventory: Inventory,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Valuation {
    #[serde(default, deserialize_with = "decimal")]
    valuation: Option<f64>,
    time_weighted_return_by_timeframe: Option<Vec<TimedValue>>,
}

#[derive(Deserialize)]
struct TimedValue {
    timeframe: Timeframe,
    #[serde(default, deserialize_with = "decimal")]
    value: Option<f64>,
}

#[derive(Deserialize)]
struct Inventory {
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    isin: String,
    name: Option<String>,
    portfolio_isin_performance: Option<PortfolioIsinPerformance>,
    quote_tick: Option<QuoteTick>,
}

#[derive(Deserialize)]
struct PortfolioIsinPerformance {
    #[serde(default, deserialize_with = "decimal")]
    valuation: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuoteTick {
    #[serde(default, deserialize_with = "decimal")]
    mid_price: Option<f64>,
    performances_by_timeframe: Option<Vec<TimedValue>>,
}

/// `ids` keeps the account and portfolio between calls, as looking them up
/// reads the session again and can take a request. Clear it when the session
/// changes.
pub fn fetch(
    client: &mut Client,
    ids: &mut Option<BrokerIds>,
) -> scalable_embed::Result<Portfolio> {
    let ids = match ids {
        Some(ids) => ids,
        None => ids.insert(client.broker_ids(None)?),
    };
    let variables = json!({"accountId": ids.account_id, "portfolioId": ids.portfolio_id});
    let data: Data = client.query_as("BrokerPortfolio", PORTFOLIO_QUERY, variables)?;
    Ok(Portfolio::from(data))
}

impl From<Data> for Portfolio {
    fn from(data: Data) -> Self {
        let BrokerPortfolio {
            valuation,
            inventory,
        } = data.account.broker_portfolio;

        let returns = valuation
            .time_weighted_return_by_timeframe
            .unwrap_or_default();
        let holdings = inventory
            .items
            .into_iter()
            .map(|item| {
                let quote = item.quote_tick;
                let performances = quote
                    .as_ref()
                    .and_then(|q| q.performances_by_timeframe.as_deref())
                    .unwrap_or_default();
                Holding {
                    name: item.name.unwrap_or(item.isin),
                    value: item.portfolio_isin_performance.and_then(|p| p.valuation),
                    price: quote.as_ref().and_then(|q| q.mid_price),
                    returns: per_timeframe(performances, |choice| choice.holdings),
                }
            })
            .collect();
        Portfolio {
            valuation: valuation.valuation,
            changes: per_timeframe(&returns, |choice| choice.portfolio),
            holdings,
        }
    }
}

/// The value for each of `TIMEFRAMES`, by the API timeframe `pick` gives it.
fn per_timeframe(values: &[TimedValue], pick: fn(TimeframeChoice) -> Timeframe) -> PerTimeframe {
    TIMEFRAMES.map(pick).map(|timeframe| {
        values
            .iter()
            .find(|v| v.timeframe == timeframe)
            .and_then(|v| v.value)
    })
}
