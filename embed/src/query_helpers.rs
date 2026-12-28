//! Timeframes and decimal deserialization for your own query results.

use serde::{Deserialize, Deserializer};

/// The API's timeframes for returns and performances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Timeframe {
    Intraday,
    TwoDays,
    OneWeek,
    OneMonth,
    ThreeMonths,
    SixMonths,
    OneYear,
    YearToDate,
    Max,
    SinceBuy,
    /// A timeframe this version of the fork doesn't know yet.
    #[serde(other)]
    Unknown,
}

/// Deserializes a finite JSON number, a finite decimal string (the API sends
/// some decimals as strings) or null. For your own types, e.g. for
/// `Client::query_as`:
/// `#[serde(default, deserialize_with = "scalable_embed::decimal")]`.
pub fn decimal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        // Not an `f64`: `sc` builds serde_json with `arbitrary_precision`,
        // under which a number, such as one spelled `1234.50`, can reach
        // `untagged` in a form that only serde_json's own type reads.
        Number(serde_json::Number),
        Text(String),
    }
    let value = match Option::<Raw>::deserialize(deserializer)? {
        None => return Ok(None),
        Some(Raw::Number(n)) => n.as_f64(),
        Some(Raw::Text(s)) => Some(s.trim().parse().map_err(serde::de::Error::custom)?),
    };
    let value = value
        .filter(|value| value.is_finite())
        .ok_or_else(|| serde::de::Error::custom("expected a finite decimal"))?;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(Debug, PartialEq, Deserialize)]
    struct Return {
        timeframe: Timeframe,
        #[serde(default, deserialize_with = "decimal")]
        value: Option<f64>,
    }

    fn parse(value: serde_json::Value) -> Return {
        serde_json::from_value(value).expect("typed")
    }

    #[test]
    fn reads_decimals_as_numbers_strings_or_nothing() {
        let value = |json| parse(json).value;

        assert_eq!(
            value(json!({"timeframe": "MAX", "value": 12.34})),
            Some(12.34)
        );
        assert_eq!(
            value(json!({"timeframe": "MAX", "value": "-5.5"})),
            Some(-5.5)
        );
        assert_eq!(value(json!({"timeframe": "MAX", "value": null})), None);
        assert_eq!(value(json!({"timeframe": "MAX"})), None);
    }

    #[test]
    fn reads_a_number_however_it_is_spelled() {
        for (text, number) in [
            ("1234.5", 1234.5),
            ("1234.50", 1234.5),
            ("0.0000052", 0.0000052),
            ("5.0E-4", 0.0005),
            ("1e2", 100.0),
            ("-7", -7.0),
        ] {
            let json = format!(r#"{{"timeframe": "MAX", "value": {text}}}"#);
            let parsed: Return = serde_json::from_str(&json).expect(text);
            assert_eq!(parsed.value, Some(number), "{text}");
            // As `Client::query_as` reads it.
            assert_eq!(
                parse(serde_json::from_str(&json).expect(text)),
                parsed,
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_non_finite_decimals() {
        for value in ["NaN", "inf", "-inf", "Infinity", "1e999"] {
            assert!(
                serde_json::from_value::<Return>(json!({"timeframe": "MAX", "value": value}))
                    .is_err(),
                "accepted {value}"
            );
        }
        // As a number, which `arbitrary_precision` reads as it is spelled.
        serde_json::from_str::<Return>(r#"{"timeframe": "MAX", "value": 1e999}"#)
            .expect_err("accepted the number 1e999");
    }

    #[test]
    fn reads_timeframes_including_new_ones() {
        let timeframe = |name: &str| parse(json!({"timeframe": name})).timeframe;

        assert_eq!(timeframe("YEAR_TO_DATE"), Timeframe::YearToDate);
        assert_eq!(timeframe("SINCE_BUY"), Timeframe::SinceBuy);
        assert_eq!(timeframe("TEN_YEARS"), Timeframe::Unknown);
    }
}
