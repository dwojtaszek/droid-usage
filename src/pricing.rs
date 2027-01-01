//! Session pricing across all sources using saved list prices and Droid multipliers.

use crate::model::{Session, Source};
use crate::multipliers::{self, MultiplierBook};
use crate::prices::{self, PriceBook};

/// Fills in `cost_usd` across all sessions.
///
/// Droid sessions are priced at their first-party `LiteLLM` list price times their Factory multiplier as of session start.
/// All other sessions keep any recorded `cost_usd` and otherwise fall back to `PriceBook::rate_at`.
pub fn price_sessions(sessions: &mut [Session], prices: &PriceBook, multipliers: &MultiplierBook) {
    for session in sessions {
        let Some(model) = session.model.as_deref() else {
            continue;
        };
        // Cursor Agent CLI does not record local token counts, and Grok Build sessions without
        // `updates.jsonl` usage report zero tokens; leave those unpriced (`-`).
        if session.source == Source::Cursor
            || (session.source == Source::Grok && session.tokens.total() == 0)
        {
            continue;
        }
        if session.source == Source::Droid {
            let Some(key) = multipliers::list_key(model).or_else(|| established_vendor_key(model))
            else {
                continue;
            };
            let Some(multiplier) = multipliers.multiplier_at(model, session.started) else {
                continue;
            };
            let Some(rate) = prices.exact_rate_at(key, session.started) else {
                continue;
            };
            session.cost_usd = Some(prices::cost_usd(&session.tokens, &rate) * multiplier)
                .filter(|c| c.is_finite());
        } else if session.cost_usd.is_none()
            && let Some(rate) = prices
                .rate_at(base_model(model), session.started)
                .or_else(|| official_fallback_rate(model))
        {
            session.cost_usd =
                Some(prices::cost_usd(&session.tokens, &rate)).filter(|c| c.is_finite());
        }
    }
}

/// Official vendor API rates for models not yet present in the `LiteLLM` snapshot.
fn official_fallback_rate(model: &str) -> Option<prices::Rate> {
    match model {
        // Source: https://subq.ai/ ($0.10 input, $0.50 output, $0.01 cache read per 1M tokens).
        "subq-savant-1.5" => Some(prices::Rate {
            input: 1e-7,
            output: 5e-7,
            cache_read: 1e-8,
            cache_write: 0.0,
        }),
        _ => None,
    }
}

/// Established-vendor `LiteLLM` key for Droid models lacking a first-party entry.
fn established_vendor_key(model: &str) -> Option<&'static str> {
    match model {
        "deepseek-v4.1-flash" | "deepseek-v4.1-flash-1017" => {
            Some("vertex_ai/deepseek-ai/deepseek-v4.1-flash-1017-maas")
        }
        _ => None,
    }
}

fn base_model(model: &str) -> &str {
    let trimmed = if let Some((base, "low" | "medium" | "high" | "xhigh")) = model.rsplit_once('-')
    {
        base.strip_suffix("-tiered").unwrap_or(base)
    } else {
        model
    };
    if matches!(
        trimmed,
        "gemini-4-hydrogen" | "gemini-helium" | "gemini-3.8-flash"
    ) {
        return trimmed;
    }
    model
}

#[derive(Default)]
pub(crate) struct Coverage {
    pub recorded: f64,
    pub estimated: f64,
    pub free: u64,
    pub zero: u64,
    pub unknown: u64,
}

impl Coverage {
    pub(crate) fn apply(
        &mut self,
        session: &mut Session,
        parts: Option<Vec<Session>>,
        prices: &PriceBook,
        multipliers: &MultiplierBook,
        models: &mut Vec<Session>,
    ) {
        let mut rows = parts.unwrap_or_else(|| vec![session.clone()]);
        let mut subtotal = None;
        for row in &mut rows {
            let recorded = row.cost_usd.is_some();
            let free = row
                .model
                .as_deref()
                .is_some_and(|m| m.ends_with(":free") || m.ends_with("-free"))
                && row.cost_usd.unwrap_or_default() == 0.0;
            if free {
                row.cost_usd = Some(0.0);
                self.free = self.free.saturating_add(row.tokens.total());
            } else {
                price_sessions(std::slice::from_mut(row), prices, multipliers);
            }
            let tokens = row.tokens.total();
            let Some(cost) = row.cost_usd else {
                self.unknown = self.unknown.saturating_add(tokens);
                continue;
            };
            if recorded && !free && cost == 0.0 {
                self.zero = self.zero.saturating_add(tokens);
            }
            if recorded {
                self.recorded += cost;
            } else {
                self.estimated += cost;
            }
            subtotal = Some(subtotal.unwrap_or_default() + cost);
        }
        session.cost_usd = subtotal;
        // Combine recorded and estimated parts for a single session/model after pricing.
        rows.sort_by(|a, b| a.model.cmp(&b.model));
        rows.dedup_by(|next, first| {
            if first.model != next.model || first.cost_usd.is_some() != next.cost_usd.is_some() {
                return false;
            }
            first.tokens.add(&next.tokens);
            first.cost_usd = first.cost_usd.zip(next.cost_usd).map(|(a, b)| a + b);
            true
        });
        models.extend(rows);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jiff::Timestamp;
    use jiff::civil::Date;

    use super::*;
    use crate::model::Tokens;
    use crate::multipliers::parse_page;
    use crate::prices::{Rate, Snapshot as PriceSnapshot, parse_table};
    use crate::testing::{RECORDED_TABLE, SAMPLE_PAGE};

    fn at(month: i8, day: i8, hour: i8) -> Timestamp {
        Date::new(2026, month, day)
            .unwrap()
            .at(hour, 0, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn list_book(day: Timestamp, models: &[(&str, f64)]) -> PriceBook {
        let rates = models
            .iter()
            .map(|(key, input)| {
                let rate = Rate {
                    input: *input,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                };
                ((*key).to_owned(), rate)
            })
            .collect::<BTreeMap<_, _>>();
        PriceBook::new(vec![PriceSnapshot {
            fetched: day,
            rates,
        }])
    }

    fn session(
        source: Source,
        model: Option<&str>,
        started: Timestamp,
        cost_usd: Option<f64>,
    ) -> Session {
        Session {
            source,
            started,
            project: None,
            model: model.map(str::to_owned),
            tokens: Tokens {
                input: 1_000_000,
                ..Tokens::default()
            },
            cost_usd,
        }
    }

    #[test]
    fn mixed_grok_turns_keep_recorded_cost_and_one_model_row() {
        let day = at(10, 11, 12);
        let mut read = crate::model::Read::default();
        let mut parts = crate::model::Parts::default();
        let mut usage = crate::model::Usage::default();
        let mut s = session(Source::Grok, Some("m"), day, None);
        usage.add(None, s.tokens, Some(3.0));
        usage.add(None, s.tokens, None);
        s.tokens.input *= 2;
        read.push_usage(&mut parts, s, usage);
        let mut coverage = Coverage::default();
        let mut models = Vec::new();
        coverage.apply(
            &mut read.sessions[0],
            parts.remove(&0),
            &list_book(day, &[("m", 2e-6)]),
            &MultiplierBook::default(),
            &mut models,
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].tokens.total(), 2_000_000);
        assert_eq!(read.sessions[0].cost_usd, Some(5.0));
        assert_eq!((coverage.recorded, coverage.estimated), (3.0, 2.0));

        let mut cov2 = Coverage::default();
        let mut models2 = Vec::new();
        for (name, recorded_cost) in [
            ("x:free", None),
            ("y-free", Some(0.0)),
            ("z:free", Some(1.0)),
            ("paid-zero", Some(0.0)),
        ] {
            let mut s2 = session(Source::OpenCode, Some(name), day, recorded_cost);
            cov2.apply(
                &mut s2,
                None,
                &list_book(day, &[("paid-zero", 1.0)]),
                &MultiplierBook::default(),
                &mut models2,
            );
        }
        assert_eq!(cov2.free, 2_000_000);
        assert_eq!(cov2.zero, 1_000_000);
        assert_eq!(cov2.recorded, 1.0);
        assert_eq!(models2.len(), 4);
    }

    #[test]
    fn pricing_keeps_recorded_costs_and_skips_unknown_models() {
        let prices = list_book(at(10, 10, 12), &[("m", 1.0)]);
        let multipliers = MultiplierBook::default();
        let mut sessions = [
            session(Source::Agy, Some("m"), at(10, 11, 12), None),
            session(Source::Agy, Some("unknown"), at(10, 11, 12), None),
            session(Source::Agy, None, at(10, 11, 12), None),
            session(Source::Agy, Some("m"), at(10, 11, 12), Some(0.0)),
        ];
        price_sessions(&mut sessions, &prices, &multipliers);
        // One million input tokens at $1 each.
        assert!(
            (sessions[0].cost_usd.unwrap() - 1_000_000.0).abs() < 1e-3,
            "a session cost is its token count times the model rate"
        );
        assert_eq!(
            sessions[1].cost_usd, None,
            "a session whose model is not in the book has no cost"
        );
        assert_eq!(
            sessions[2].cost_usd, None,
            "a session with no model has no cost"
        );
        assert_eq!(
            sessions[3].cost_usd,
            Some(0.0),
            "a recorded cost is kept even when the book has a rate"
        );
    }

    #[test]
    fn base_model_strips_tiered_effort_suffix_and_vendor_key_maps_deepseek() {
        assert_eq!(base_model("gemini-helium-tiered-xhigh"), "gemini-helium");
        assert_eq!(base_model("gemini-4-hydrogen-high"), "gemini-4-hydrogen");
        assert_eq!(base_model("other-tiered-high"), "other-tiered-high");
        assert_eq!(
            established_vendor_key("deepseek-v4.1-flash"),
            Some("vertex_ai/deepseek-ai/deepseek-v4.1-flash-1017-maas")
        );
        assert_eq!(
            established_vendor_key("deepseek-v4.1-flash-1017"),
            Some("vertex_ai/deepseek-ai/deepseek-v4.1-flash-1017-maas")
        );
        assert_eq!(established_vendor_key("unknown"), None);
        assert_eq!(
            official_fallback_rate("subq-savant-1.5"),
            Some(Rate {
                input: 1e-7,
                output: 5e-7,
                cache_read: 1e-8,
                cache_write: 0.0,
            })
        );
        assert_eq!(official_fallback_rate("unknown"), None);
    }

    #[test]
    fn droid_sessions_cost_list_price_times_multiplier() {
        const PAGE: &str = "\
| Model | Model ID | Multiplier | Reasoning |
| --- | --- | --- | --- |
| GPT-5.6 Sol<sup>†</sup> | `gpt-5.6-sol` | 1.6× | `none`, `low` |
| GPT-5.6 Sol Fast<sup>†</sup> | `gpt-5.6-sol-fast` | 3.2× | `none` |
| GLM-5.2 | `glm-5.2` | 0.56× | `off` |

<Note>
<sup>†</sup> Promotional pricing. GPT-5.6 Sol bills at 1.6× through November 22, 2026, then returns to 2×.

<sup>†</sup> Promotional pricing. GPT-5.6 Sol Fast bills at 3.2× through November 22, 2026, then returns to 4×.
</Note>";
        let prices = list_book(at(10, 1, 0), &[("gpt-5.6-sol", 2e-6)]);
        let multipliers = MultiplierBook::new(vec![parse_page(PAGE, at(10, 1, 0)).unwrap()]);
        let mut sessions = [
            session(Source::Droid, Some("gpt-5.6-sol"), at(10, 2, 0), None),
            session(Source::Droid, Some("gpt-5.6-sol-fast"), at(10, 2, 0), None),
            session(Source::Droid, Some("gpt-5.6-sol"), at(11, 25, 0), None),
        ];
        price_sessions(&mut sessions, &prices, &multipliers);
        // One million input tokens at $2e-6 each, times the multiplier in effect.
        assert!(
            (sessions[0].cost_usd.unwrap() - 2.0 * 1.6).abs() < 1e-9,
            "the first session costs list price times the multiplier in effect"
        );
        assert!(
            (sessions[1].cost_usd.unwrap() - 2.0 * 3.2).abs() < 1e-9,
            "a fast-variant session is billed at its own multiplier"
        );
        assert!(
            (sessions[2].cost_usd.unwrap() - 2.0 * 2.0).abs() < 1e-9,
            "a session after the promotion ends is billed at the regular rate"
        );
    }

    #[test]
    fn droid_sessions_without_a_list_price_or_multiplier_stay_unpriced() {
        // Only a third-party key is present, so the first-party lookup must not match it.
        let prices = list_book(at(10, 1, 0), &[("azure/gpt-5.6-sol", 2e-6)]);
        let multipliers = MultiplierBook::new(vec![parse_page(SAMPLE_PAGE, at(10, 1, 0)).unwrap()]);
        let mut sessions = [
            session(Source::Droid, Some("gpt-5.6-sol"), at(10, 2, 0), None),
            session(Source::Droid, Some("glm-5.2"), at(10, 2, 0), None),
            session(Source::Droid, Some("gemini-4-argon"), at(10, 2, 0), None),
        ];
        price_sessions(&mut sessions, &prices, &multipliers);
        assert!(
            sessions.iter().all(|session| session.cost_usd.is_none()),
            "no session is priced without a first-party list price and multiplier"
        );
    }

    #[test]
    fn non_droid_sources_ignore_multipliers_and_use_list_price() {
        let prices = list_book(at(10, 1, 0), &[("gpt-5.6-sol", 2e-6)]);
        let multipliers = MultiplierBook::new(vec![parse_page(SAMPLE_PAGE, at(10, 1, 0)).unwrap()]);
        let mut session = session(Source::Agy, Some("gpt-5.6-sol"), at(10, 2, 0), None);
        price_sessions(std::slice::from_mut(&mut session), &prices, &multipliers);
        assert!(
            (session.cost_usd.unwrap() - 2.0).abs() < 1e-9,
            "a non-Droid session uses list price without Droid's multiplier"
        );
    }

    #[test]
    fn recorded_table_and_page_price_a_droid_session() {
        const RECORDED_PAGE: &str = include_str!("../tests/recorded/models-page.md");
        let when = at(10, 25, 4);
        let prices = PriceBook::new(vec![parse_table(RECORDED_TABLE, when).unwrap()]);
        let multipliers = MultiplierBook::new(vec![parse_page(RECORDED_PAGE, when).unwrap()]);
        let mut s = Session {
            source: Source::Droid,
            started: at(10, 25, 9),
            project: None,
            model: Some("gpt-5.6-sol".to_owned()),
            tokens: Tokens {
                input: 1_000,
                output: 500,
                cache_read: 2_000,
                cache_write: 0,
            },
            cost_usd: None,
        };
        price_sessions(std::slice::from_mut(&mut s), &prices, &multipliers);

        // List price: 1000 × $4e-6 + 500 × $2e-5 + 2000 × $4e-7 = $0.0148. Droid bills 2× that.
        let cost = s.cost_usd.unwrap();
        assert!((cost - 0.0296).abs() < 1e-12, "cost was {cost}");
    }

    #[test]
    fn promo_end_day_boundary_applies_through_multipliers_in_pricing() {
        let prices = list_book(at(10, 1, 0), &[("gpt-5.6-sol", 2e-6)]);
        let multipliers = MultiplierBook::new(vec![parse_page(SAMPLE_PAGE, at(10, 1, 0)).unwrap()]);
        let last_day = Date::new(2026, 11, 22)
            .unwrap()
            .at(23, 59, 59, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp();
        let mut s = session(Source::Droid, Some("gpt-5.6-sol"), last_day, None);
        price_sessions(std::slice::from_mut(&mut s), &prices, &multipliers);
        assert!((s.cost_usd.unwrap() - 2.0 * 1.6).abs() < 1e-9);
    }

    #[test]
    fn non_finite_computed_costs_leave_sessions_unpriced() {
        let prices = list_book(at(10, 1, 0), &[("gpt-5.6-sol", f64::MAX)]);
        let multipliers = MultiplierBook::new(vec![parse_page(SAMPLE_PAGE, at(10, 1, 0)).unwrap()]);
        let mut sessions = [
            session(Source::Droid, Some("gpt-5.6-sol"), at(10, 2, 0), None),
            session(Source::Agy, Some("gpt-5.6-sol"), at(10, 2, 0), None),
        ];
        price_sessions(&mut sessions, &prices, &multipliers);
        assert_eq!(
            sessions[0].cost_usd, None,
            "an overflowed Droid cost stays None instead of inf"
        );
        assert_eq!(
            sessions[1].cost_usd, None,
            "an overflowed list-price cost stays None instead of inf"
        );
    }

    #[test]
    fn cursor_sessions_stay_unpriced_even_when_model_is_in_price_book() {
        let prices = list_book(at(10, 1, 0), &[("gpt-5.6-sol", 2e-6)]);
        let multipliers = MultiplierBook::default();
        let mut cursor_session = Session {
            source: Source::Cursor,
            started: at(10, 2, 0),
            project: None,
            model: Some("gpt-5.6-sol".to_owned()),
            tokens: Tokens::default(),
            cost_usd: None,
        };
        price_sessions(
            std::slice::from_mut(&mut cursor_session),
            &prices,
            &multipliers,
        );
        assert_eq!(
            cursor_session.cost_usd, None,
            "Cursor sessions have no local token counts and must stay unpriced"
        );
    }

    #[test]
    fn grok_sessions_stay_unpriced_even_when_model_is_in_price_book() {
        let prices = list_book(at(10, 1, 0), &[("xai/grok-4.6", 2e-6)]);
        let multipliers = MultiplierBook::default();
        let mut grok_session = Session {
            source: Source::Grok,
            started: at(10, 2, 0),
            project: None,
            model: Some("grok-4.6".to_owned()),
            tokens: Tokens::default(),
            cost_usd: None,
        };
        price_sessions(
            std::slice::from_mut(&mut grok_session),
            &prices,
            &multipliers,
        );
        assert_eq!(
            grok_session.cost_usd, None,
            "Grok sessions have no local token counts and must stay unpriced"
        );
    }

    #[test]
    fn grok_sessions_with_tokens_use_recorded_cost_or_fall_back_to_price_book() {
        let prices = list_book(at(10, 1, 0), &[("xai/grok-4.6", 2e-6)]);
        let multipliers = MultiplierBook::default();
        let mut sessions = [
            session(Source::Grok, Some("grok-4.6"), at(10, 2, 0), None),
            session(Source::Grok, Some("grok-4.6"), at(10, 2, 0), Some(0.42)),
        ];
        price_sessions(&mut sessions, &prices, &multipliers);
        assert!((sessions[0].cost_usd.unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(sessions[1].cost_usd, Some(0.42));
    }
}
