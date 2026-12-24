//! A [`RiskManager`] that looks at the crowd mood around a coin before a buy order goes out.
//!
//! Daily mention counts and the Sentiment Index (0 very bearish, 100 very bullish) come from
//! the AssetFeed API (<https://assetfeed.com/market-data/api>). They are loaded once at startup,
//! because [`RiskManager::check`] is synchronous and must not wait on the network.
//!
//! The example sends nothing to an exchange: it asks the RiskManager about one sample buy order
//! per instrument and prints the answers. Run it from the workspace root:
//!
//! ```text
//! ASSETFEED_API_KEY=your_key cargo run -p barter --example engine_risk_manager_crowd_mood
//! ```
//!
//! *For demonstration only. The data is not a price feed and not a trading signal.*

use barter::{
    engine::state::{
        EngineState, global::DefaultGlobalData, instrument::data::DefaultInstrumentMarketData,
    },
    risk::{RiskApproved, RiskManager, RiskRefused},
    system::config::SystemConfig,
};
use barter_execution::order::{
    OrderKey, OrderKind, TimeInForce,
    id::{ClientOrderId, StrategyId},
    request::{OrderRequestCancel, OrderRequestOpen, RequestOpen},
};
use barter_instrument::{Side, index::IndexedInstruments, instrument::InstrumentIndex};
use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use std::{collections::HashMap, error::Error, fs::File, io::BufReader, time::Duration};

const FILE_PATH_SYSTEM_CONFIG: &str = "barter/examples/config/system_config.json";
const API_URL: &str = "https://api.assetfeed.com/api/v2";

/// Days of history to ask for.
const DAYS: u8 = 7;

/// The data arrives with a delay. Older than this is treated as no data at all.
const MAX_DATA_AGE_DAYS: i64 = 4;

/// Instruments of the example config, and the coin each one is known as in the API.
const COINS: [(&str, &str); 3] = [
    ("BTCUSDT", "bitcoin"),
    ("ETHUSDT", "ethereum"),
    ("SOLUSDT", "solana"),
];

/// One day of a `get_chart_data` series.
#[derive(Debug, Clone, Deserialize)]
struct Point {
    date: NaiveDate,
    value: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ChartResponse {
    data: ChartData,
}

#[derive(Debug, Deserialize)]
struct ChartData {
    series: Vec<Point>,
}

/// Recent daily mention counts and Sentiment Index values of one coin.
#[derive(Debug, Clone, Default)]
struct CoinMood {
    mentions: Vec<Point>,
    index: Vec<Point>,
}

/// Days that have a value, oldest first.
fn known_days(series: &[Point]) -> Vec<(NaiveDate, f64)> {
    let mut days = series
        .iter()
        .filter_map(|point| point.value.map(|value| (point.date, value)))
        .collect::<Vec<_>>();
    days.sort_by_key(|(date, _)| *date);
    days
}

/// Refuses buys when the latest day looks bearish, or when mentions suddenly jump.
#[derive(Debug, Clone)]
struct CrowdMoodRiskManager {
    moods: HashMap<InstrumentIndex, CoinMood>,
    /// Lowest Sentiment Index that still allows a buy.
    min_index: f64,
    /// Highest allowed ratio of the latest mention count to the average of the days before it.
    max_mention_spike: f64,
}

impl CrowdMoodRiskManager {
    fn new(moods: HashMap<InstrumentIndex, CoinMood>) -> Self {
        Self {
            moods,
            min_index: 40.0,
            max_mention_spike: 3.0,
        }
    }

    /// Why a buy should be refused, or `None` to let it through.
    fn refusal(&self, mood: &CoinMood, today: NaiveDate) -> Option<String> {
        let is_recent = |date: NaiveDate| (today - date).num_days() <= MAX_DATA_AGE_DAYS;

        let index = known_days(&mood.index);
        let Some(&(date, value)) = index.last().filter(|(date, _)| is_recent(*date)) else {
            return Some("no recent Sentiment Index".to_string());
        };
        if value < self.min_index {
            return Some(format!(
                "Sentiment Index {value} on {date} is below {}",
                self.min_index
            ));
        }

        let mentions = known_days(&mood.mentions);
        let Some((&(date, latest), earlier)) = mentions
            .split_last()
            .filter(|((date, _), earlier)| is_recent(*date) && !earlier.is_empty())
        else {
            return Some("not enough recent mention counts".to_string());
        };
        let average = earlier.iter().map(|(_, value)| value).sum::<f64>() / earlier.len() as f64;
        if latest > average * self.max_mention_spike {
            return Some(format!(
                "mentions jumped to {latest} on {date}, average before was {average:.0}"
            ));
        }

        None
    }
}

/// True unless the order is a sell, or a buy that only reduces an open short.
fn adds_long_exposure(side: Side, quantity: Decimal, position: Option<(Side, Decimal)>) -> bool {
    match (side, position) {
        (Side::Sell, _) => false,
        (Side::Buy, Some((Side::Sell, short))) => quantity > short,
        (Side::Buy, _) => true,
    }
}

impl RiskManager for CrowdMoodRiskManager {
    type State = EngineState<DefaultGlobalData, DefaultInstrumentMarketData>;

    fn check(
        &self,
        state: &Self::State,
        cancels: impl IntoIterator<Item = OrderRequestCancel>,
        opens: impl IntoIterator<Item = OrderRequestOpen>,
    ) -> (
        impl IntoIterator<Item = RiskApproved<OrderRequestCancel>>,
        impl IntoIterator<Item = RiskApproved<OrderRequestOpen>>,
        impl IntoIterator<Item = RiskRefused<OrderRequestCancel>>,
        impl IntoIterator<Item = RiskRefused<OrderRequestOpen>>,
    ) {
        let today = Utc::now().date_naive();
        let mut approved = Vec::new();
        let mut refused = Vec::new();

        for order in opens {
            let position = state
                .instruments
                .instrument_index(&order.key.instrument)
                .position
                .current
                .as_ref()
                .map(|position| (position.side, position.quantity_abs));

            // Instruments without mood data loaded are not this RiskManager's business
            let reason = self
                .moods
                .get(&order.key.instrument)
                .filter(|_| adds_long_exposure(order.state.side, order.state.quantity, position))
                .and_then(|mood| self.refusal(mood, today));

            match reason {
                Some(reason) => refused.push(RiskRefused::new(order, reason)),
                None => approved.push(RiskApproved::new(order)),
            }
        }

        (
            cancels.into_iter().map(RiskApproved::new),
            approved,
            std::iter::empty(),
            refused,
        )
    }
}

/// Fetch one daily series. `kind` is "mentions" or "index".
async fn fetch_series(
    client: &reqwest::Client,
    api_url: &str,
    api_key: &str,
    coin: &str,
    kind: &str,
) -> Result<Vec<Point>, Box<dyn Error>> {
    let days = DAYS.to_string();
    let response = client
        .get(format!("{api_url}/get_chart_data"))
        .query(&[
            ("class", "crypto"),
            ("identifier", coin),
            ("kind", kind),
            ("days", days.as_str()),
        ])
        .bearer_auth(api_key)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("AssetFeed returned {status}: {body}").into());
    }

    Ok(response.json::<ChartResponse>().await?.data.series)
}

async fn fetch_mood(
    client: &reqwest::Client,
    api_url: &str,
    api_key: &str,
    coin: &str,
) -> Result<CoinMood, Box<dyn Error>> {
    Ok(CoinMood {
        mentions: fetch_series(client, api_url, api_key, coin, "mentions").await?,
        index: fetch_series(client, api_url, api_key, coin, "index").await?,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let api_key = std::env::var("ASSETFEED_API_KEY")
        .map_err(|_| "set the ASSETFEED_API_KEY environment variable")?;

    let file = File::open(FILE_PATH_SYSTEM_CONFIG)?;
    let SystemConfig { instruments, .. } = serde_json::from_reader(BufReader::new(file))?;
    let instruments = IndexedInstruments::new(instruments);
    let state = EngineState::builder(&instruments, DefaultGlobalData, |_| {
        DefaultInstrumentMarketData::default()
    })
    .build::<DefaultInstrumentMarketData>();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let mut moods = HashMap::new();
    let mut names = HashMap::new();
    for instrument in instruments.instruments() {
        let symbol = instrument.value.name_exchange.name().as_str();
        let Some((_, coin)) = COINS.iter().find(|(name, _)| *name == symbol) else {
            continue;
        };

        // A coin that fails to load keeps an empty mood, so its buys are refused
        let mood = fetch_mood(&client, API_URL, &api_key, coin)
            .await
            .unwrap_or_else(|error| {
                eprintln!("{coin}: {error}");
                CoinMood::default()
            });
        moods.insert(instrument.key, mood);
        names.insert(instrument.key, symbol.to_string());
    }

    // Sample orders. The price and quantity are placeholders and play no part in the check.
    let orders = instruments
        .instruments()
        .iter()
        .map(|instrument| OrderRequestOpen {
            key: OrderKey::new(
                instrument.value.exchange.key,
                instrument.key,
                StrategyId::new("sample"),
                ClientOrderId::new(instrument.key.to_string()),
            ),
            state: RequestOpen {
                side: Side::Buy,
                price: dec!(1),
                quantity: dec!(1),
                kind: OrderKind::Market,
                time_in_force: TimeInForce::ImmediateOrCancel,
            },
        });

    let risk = CrowdMoodRiskManager::new(moods);
    let (_, approved, _, refused) = risk.check(&state, std::iter::empty(), orders);

    for order in approved {
        println!("{}: buy approved", names[&order.0.key.instrument]);
    }
    for order in refused {
        let name = &names[&order.item.key.instrument];
        println!("{name}: buy refused, {}", order.reason);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Days;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread::JoinHandle,
    };

    fn day(days_ago: u64) -> NaiveDate {
        Utc::now().date_naive() - Days::new(days_ago)
    }

    /// Seven days ending the day before yesterday.
    fn week(values: [f64; 7]) -> Vec<Point> {
        values
            .iter()
            .zip((2..9).rev())
            .map(|(value, days_ago)| Point {
                date: day(days_ago),
                value: Some(*value),
            })
            .collect()
    }

    fn calm() -> CoinMood {
        CoinMood {
            mentions: week([100.0, 110.0, 90.0, 100.0, 105.0, 95.0, 120.0]),
            index: week([50.0, 52.0, 55.0, 53.0, 57.0, 56.0, 58.0]),
        }
    }

    fn refusal(mood: &CoinMood) -> Option<String> {
        CrowdMoodRiskManager::new(HashMap::new()).refusal(mood, day(0))
    }

    #[test]
    fn calm_week_is_approved() {
        assert_eq!(refusal(&calm()), None);
    }

    #[test]
    fn bearish_latest_day_is_refused() {
        let mut mood = calm();
        mood.index = week([60.0, 55.0, 50.0, 48.0, 45.0, 41.0, 22.0]);

        assert!(refusal(&mood).unwrap().contains("Sentiment Index 22"));
    }

    #[test]
    fn mention_spike_is_refused() {
        let mut mood = calm();
        mood.mentions = week([100.0, 100.0, 100.0, 100.0, 100.0, 100.0, 900.0]);

        assert!(refusal(&mood).unwrap().contains("mentions jumped to 900"));
    }

    #[test]
    fn missing_or_old_data_is_refused() {
        assert!(refusal(&CoinMood::default()).is_some());

        let mut old = calm();
        for point in old.index.iter_mut() {
            point.date = point.date - Days::new(10);
        }
        assert!(refusal(&old).is_some());
    }

    #[test]
    fn only_buys_that_add_long_exposure_are_gated() {
        let short = Some((Side::Sell, dec!(2)));

        assert!(adds_long_exposure(Side::Buy, dec!(1), None));
        assert!(!adds_long_exposure(Side::Sell, dec!(1), None));
        assert!(!adds_long_exposure(Side::Buy, dec!(2), short));
        assert!(adds_long_exposure(Side::Buy, dec!(3), short));
    }

    #[test]
    fn check_splits_orders_by_mood() {
        let file = File::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/config/system_config.json"
        ))
        .unwrap();
        let config: SystemConfig = serde_json::from_reader(BufReader::new(file)).unwrap();
        let instruments = IndexedInstruments::new(config.instruments);
        let state = EngineState::builder(&instruments, DefaultGlobalData, |_| {
            DefaultInstrumentMarketData::default()
        })
        .build::<DefaultInstrumentMarketData>();

        let order = |index: usize, side: Side| OrderRequestOpen {
            key: OrderKey::new(
                instruments.instruments()[index].value.exchange.key,
                InstrumentIndex(index),
                StrategyId::new("test"),
                ClientOrderId::new("test"),
            ),
            state: RequestOpen {
                side,
                price: dec!(1),
                quantity: dec!(1),
                kind: OrderKind::Market,
                time_in_force: TimeInForce::ImmediateOrCancel,
            },
        };

        // Instrument 0 has no usable data, instrument 1 is calm, instrument 2 is not tracked
        let risk = CrowdMoodRiskManager::new(HashMap::from([
            (InstrumentIndex(0), CoinMood::default()),
            (InstrumentIndex(1), calm()),
        ]));
        let (_, approved, _, refused) = risk.check(
            &state,
            std::iter::empty(),
            [
                order(0, Side::Buy),
                order(0, Side::Sell),
                order(1, Side::Buy),
                order(2, Side::Buy),
            ],
        );

        assert_eq!(approved.into_iter().count(), 3);
        let refused = refused.into_iter().collect::<Vec<_>>();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].item.key.instrument, InstrumentIndex(0));
    }

    /// Serve one HTTP response on localhost and hand back the request that was received.
    fn serve_once(status: &str, body: String) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0, "connection closed before the request ended");
                request.extend_from_slice(&buffer[..read]);
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });

        (url, server)
    }

    #[tokio::test]
    async fn fetches_seven_days_with_the_key_in_the_header() {
        let series = (2..9)
            .rev()
            .map(|days_ago| format!(r#"{{"date":"{}","value":1184}}"#, day(days_ago)))
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(
            r#"{{"success":true,"data":{{"asset":{{"class":"crypto","identifier":"bitcoin",
            "name":"Bitcoin"}},"kind":"mentions","unit":"mentions per day","days":7,
            "series":[{series}]}},"meta":null}}"#
        );
        let (url, server) = serve_once("200 OK", body);

        let points = fetch_series(
            &reqwest::Client::new(),
            &url,
            "test-key",
            "bitcoin",
            "mentions",
        )
        .await
        .unwrap();

        assert_eq!(points.len(), 7);
        assert_eq!(points.last().unwrap().date, day(2));

        let request = server.join().unwrap().to_lowercase();
        assert!(request.starts_with(
            "get /get_chart_data?class=crypto&identifier=bitcoin&kind=mentions&days=7 "
        ));
        assert!(request.contains("authorization: bearer test-key"));
    }

    #[tokio::test]
    async fn api_error_is_reported() {
        let body = r#"{"success":false,"error":{"code":"unauthorized"}}"#.to_string();
        let (url, server) = serve_once("401 Unauthorized", body);

        let error = fetch_series(
            &reqwest::Client::new(),
            &url,
            "test-key",
            "bitcoin",
            "index",
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("401"));
        server.join().unwrap();
    }
}
