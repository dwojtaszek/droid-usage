//! Droid model multipliers from Factory's models page, kept as dated local snapshots beside the price table.
//!
//! Droid bills a session at the model's list price times its multiplier. Factory lists the multipliers on its models page, with promotions that end on a fixed date. A snapshot is the page's table at one moment. It is written only when it changes, and a session uses the snapshot in effect when it started.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;

use jiff::Timestamp;
use jiff::civil::Date;
use serde_json::{Map, Value, json};

use crate::model::{format_utc_timestamp, parse_timestamp};
use crate::snapshots::{Loaded, Refresh, lookup_in_effect, read_book, save_if_changed};

/// The models page this module reads.
pub const SOURCE_URL: &str = "https://docs.factory.com/models.md";

/// The `LiteLLM` key holding each Droid model's first-party list price (`droid_id<TAB>litellm_key`). A model not listed here is unpriced, because a third-party host's price is not Droid's basis.
const LIST_KEYS_TSV: &str = include_str!("droid-list-keys.tsv");

fn list_keys() -> impl Iterator<Item = (&'static str, &'static str)> {
    LIST_KEYS_TSV
        .lines()
        .filter_map(|line| line.split_once('\t'))
}

/// A promotion that ends on a day. Sessions that start on or before `through` (UTC) pay the main multiplier. Later ones pay `after`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Promo {
    /// Last day of the promotion, in UTC.
    pub through: Date,
    /// Multiplier once the promotion has ended.
    pub after: f64,
}

/// One model's multiplier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Multiplier {
    /// Multiplier before any promotion ends.
    pub rate: f64,
    /// Promotion that changes the multiplier, if any.
    pub promo: Option<Promo>,
}

impl Multiplier {
    /// The multiplier for a session that started on `day` (UTC).
    #[must_use]
    pub fn on(&self, day: Date) -> f64 {
        match self.promo {
            Some(promo) if day > promo.through => promo.after,
            _ => self.rate,
        }
    }
}

/// Every model's multiplier as read at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// When the page was fetched (UTC).
    pub fetched: Timestamp,
    /// Multipliers keyed by Droid model ID.
    pub models: BTreeMap<String, Multiplier>,
}

/// Why the models page could not be used.
#[derive(Debug)]
pub enum PageError {
    /// The page has no model rows.
    NoModels,
    /// A model ID is listed in two rows. Holds the ID.
    DuplicateModel(String),
    /// A promotion note is malformed, or it does not match exactly one model row. Holds the note's line.
    Note(String),
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoModels => write!(f, "models page has no model rows"),
            Self::DuplicateModel(id) => write!(f, "models page lists model {id} more than once"),
            Self::Note(line) => write!(f, "models page has an unreadable promotion note: {line}"),
        }
    }
}

impl Error for PageError {}

/// A promotion note read from the page, before it is matched to a model row.
struct Note {
    line: String,
    name: String,
    rate: f64,
    promo: Promo,
}

/// Reads the models page into a snapshot. Model rows look like `| Name | `id` | 0.8× | ... |`. Promotions come from notes such as `bills at 1.6× through November 22, 2026, then returns to 2×.`
///
/// # Errors
///
/// Returns an error when the page has no model rows, when a model ID is listed twice, or when a promotion note is malformed or does not match exactly one row.
pub fn parse_page(text: &str, fetched: Timestamp) -> Result<Snapshot, PageError> {
    let mut models = BTreeMap::new();
    let mut ids_by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut notes = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some((name, id, rate)) = model_row(line) {
            ids_by_name
                .entry(name.to_owned())
                .or_default()
                .push(id.to_owned());
            if models
                .insert(id.to_owned(), Multiplier { rate, promo: None })
                .is_some()
            {
                return Err(PageError::DuplicateModel(id.to_owned()));
            }
        } else if line.contains(" bills at ") {
            notes.push(note(line)?);
        }
    }
    if models.is_empty() {
        return Err(PageError::NoModels);
    }
    for note in notes {
        let unmatched = || PageError::Note(note.line.clone());
        // A note names a row only when exactly one row carries that name.
        let [id] = ids_by_name.get(&note.name).map_or(&[][..], Vec::as_slice) else {
            return Err(unmatched());
        };
        let entry = models.get_mut(id).ok_or_else(unmatched)?;
        // Both rates come from page text, so the same value parses to the same number.
        if entry.rate.total_cmp(&note.rate).is_ne() {
            return Err(unmatched());
        }
        entry.promo = Some(note.promo);
    }
    Ok(Snapshot { fetched, models })
}

/// The display name, model ID, and multiplier of a model row, or `None` for any other line.
fn model_row(line: &str) -> Option<(&str, &str, f64)> {
    if !line.starts_with('|') {
        return None;
    }
    let mut cells = line.split('|').map(str::trim).skip(1);
    let name = cells.next()?;
    let id = cells.next()?.strip_prefix('`')?.strip_suffix('`')?;
    let rate = multiplier_text(cells.next()?)?;
    Some((plain_name(name), id, rate))
}

/// A display name without its footnote marker, such as `<sup>†</sup>`.
fn plain_name(name: &str) -> &str {
    name.split('<').next().unwrap_or(name).trim()
}

/// A multiplier written as a number followed by `×`. Only finite positive numbers pass.
fn multiplier_text(text: &str) -> Option<f64> {
    valid_multiplier(text.strip_suffix('×')?.parse().ok()?)
}

/// Passes only finite positive multipliers, for both page text and saved snapshots.
fn valid_multiplier(rate: f64) -> Option<f64> {
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

/// Reads a promotion note such as `<sup>†</sup> Promotional pricing. GPT-5.6 Sol bills at 1.6× through November 22, 2026, then returns to 2×.`
#[expect(
    clippy::map_err_ignore,
    reason = "any date parse failure reports the full note line via PageError::Note"
)]
fn note(line: &str) -> Result<Note, PageError> {
    let fail = || PageError::Note(line.to_owned());
    let text = line
        .split_once("Promotional pricing. ")
        .map(|(_, text)| text)
        .ok_or_else(fail)?;
    let (name, rest) = text.split_once(" bills at ").ok_or_else(fail)?;
    let (rate, rest) = rest.split_once(" through ").ok_or_else(fail)?;
    let (through, after) = rest.split_once(", then returns to ").ok_or_else(fail)?;
    Ok(Note {
        line: line.to_owned(),
        name: plain_name(name).to_owned(),
        rate: multiplier_text(rate).ok_or_else(fail)?,
        promo: Promo {
            through: Date::strptime("%B %d, %Y", through)
                .or_else(|_| Date::strptime("%b %d, %Y", through))
                .map_err(|_| fail())?,
            after: multiplier_text(after.trim_end_matches('.')).ok_or_else(fail)?,
        },
    })
}

impl Snapshot {
    /// The snapshot as stored on disk.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let models: Map<String, Value> = self
            .models
            .iter()
            .map(|(id, multiplier)| {
                let promo = multiplier.promo.map_or(Value::Null, |promo| {
                    json!({
                        "through": promo.through.strftime("%Y-%m-%d").to_string(),
                        "after": promo.after,
                    })
                });
                (
                    id.clone(),
                    json!({ "rate": multiplier.rate, "promo": promo }),
                )
            })
            .collect();
        json!({
            "fetched": format_utc_timestamp(self.fetched),
            "models": models,
        })
    }

    /// Reads a snapshot back from the form `to_json` writes. Returns `None` when a field is missing or a multiplier is invalid.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let fetched = parse_timestamp(value["fetched"].as_str()?)?;
        let models = value["models"]
            .as_object()?
            .iter()
            .map(|(id, entry)| {
                let promo = match &entry["promo"] {
                    Value::Null => None,
                    promo => Some(Promo {
                        through: Date::strptime("%Y-%m-%d", promo["through"].as_str()?).ok()?,
                        after: valid_multiplier(promo["after"].as_f64()?)?,
                    }),
                };
                let multiplier = Multiplier {
                    rate: valid_multiplier(entry["rate"].as_f64()?)?,
                    promo,
                };
                Some((id.clone(), multiplier))
            })
            .collect::<Option<BTreeMap<_, _>>>()?;
        (!models.is_empty()).then_some(Self { fetched, models })
    }
}

/// All saved snapshots, oldest first.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MultiplierBook {
    snapshots: Vec<Snapshot>,
}

impl MultiplierBook {
    /// A book holding `snapshots`, sorted oldest first.
    #[must_use]
    pub fn new(mut snapshots: Vec<Snapshot>) -> Self {
        snapshots.sort_by_key(|snapshot| snapshot.fetched);
        Self { snapshots }
    }

    /// True when no snapshot is saved.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }

    /// The multiplier for `model` for a session that started at `at`, from the snapshot in effect at that time. Uses the earliest snapshot when `at` comes before all of them.
    #[must_use]
    pub fn multiplier_at(&self, model: &str, at: Timestamp) -> Option<f64> {
        let day = at.to_zoned(jiff::tz::TimeZone::UTC).date();
        lookup_in_effect(
            &self.snapshots,
            at,
            |snapshot| snapshot.fetched,
            |snapshot| {
                snapshot
                    .models
                    .get(model)
                    .map(|multiplier| multiplier.on(day))
            },
        )
    }
}

/// The `LiteLLM` key for a Droid model's list price. A fast variant uses its base model's price, since its multiplier carries the premium (suffix stripping mirrored in `tests/golden/anonymize.py`).
#[must_use]
pub(crate) fn list_key(model: &str) -> Option<&'static str> {
    let base = model
        .strip_suffix("-ultrafast")
        .or_else(|| model.strip_suffix("-fast"))
        .unwrap_or(model);
    match base {
        "gemini-helium" => Some("gemini/gemini-helium"),
        "kimi-k2.6" => Some("moonshot/kimi-k2.6"),
        "claude-opus-5-6" => Some("claude-opus-5-6"),
        "claude-sonnet-5-6" => Some("claude-sonnet-5-6"),
        _ => list_keys().find(|(id, _)| *id == base).map(|(_, key)| key),
    }
}

/// Reads every snapshot in `dir`, and names the `.json` files it had to skip. A missing folder is an empty book.
///
/// # Errors
///
/// Returns an error when `dir` exists but cannot be read.
pub fn read(dir: &Path) -> io::Result<Loaded<MultiplierBook>> {
    read_book(dir, Snapshot::from_json, MultiplierBook::new)
}

/// Saves `snapshot` in `dir` when any multiplier differs from the newest saved one. Nothing is written when they match.
///
/// # Errors
///
/// Returns an error when `dir` cannot be read or written.
pub fn save(dir: &Path, snapshot: &Snapshot) -> io::Result<Refresh> {
    save_if_changed(
        dir,
        snapshot.fetched,
        Snapshot::from_json,
        |existing| existing.fetched,
        |newest| newest.models == snapshot.models,
        || snapshot.to_json(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use proptest::prelude::{prop, prop_assert, prop_assert_eq, proptest};

    use super::*;
    use crate::prices::PriceBook;
    use crate::testing::{RECORDED_TABLE, ScratchDir};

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

    fn at(month: i8, day: i8, hour: i8) -> Timestamp {
        Date::new(2026, month, day)
            .unwrap()
            .at(hour, 0, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn page_snapshot(fetched: Timestamp) -> Snapshot {
        parse_page(PAGE, fetched).unwrap()
    }

    #[test]
    fn page_rows_and_promotions_are_read() {
        let snapshot = page_snapshot(at(10, 12, 0));
        assert_eq!(
            snapshot.models.len(),
            3,
            "the models page yields exactly three model rows"
        );
        assert_eq!(
            snapshot.models["glm-5.2"].rate, 0.56,
            "glm-5.2 has the base rate listed on the page"
        );
        let promo = snapshot.models["gpt-5.6-sol"].promo.unwrap();
        assert_eq!(
            promo.through,
            Date::new(2026, 11, 22).unwrap(),
            "the gpt-5.6-sol promotion ends on the last listed day"
        );
        assert_eq!(
            promo.after, 2.0,
            "the promotion returns to the 2x rate after it ends"
        );
        assert_eq!(
            snapshot.models["gpt-5.6-sol-fast"].promo.unwrap().after,
            4.0,
            "the fast variant keeps its own promotion return rate"
        );
    }

    #[test]
    fn promotion_ends_after_its_last_day() {
        let snapshot = page_snapshot(at(10, 12, 0));
        let book = MultiplierBook::new(vec![snapshot]);
        assert_eq!(
            book.multiplier_at("gpt-5.6-sol", at(11, 22, 23)),
            Some(1.6),
            "a promotion still applies during its final hour"
        );
        assert_eq!(
            book.multiplier_at("gpt-5.6-sol", at(11, 23, 0)),
            Some(2.0),
            "the rate reverts once the promotion's last day has passed"
        );
        assert_eq!(
            book.multiplier_at("glm-5.2", at(11, 23, 0)),
            Some(0.56),
            "a model with no promotion keeps its base rate"
        );
        assert_eq!(
            book.multiplier_at("unknown", at(11, 23, 0)),
            None,
            "a model missing from the book has no multiplier"
        );
    }

    #[test]
    fn page_errors_say_what_is_wrong() {
        assert_eq!(
            PageError::NoModels.to_string(),
            "models page has no model rows",
            "a page with no model rows gives a clear error message"
        );
        assert_eq!(
            PageError::Note("GPT note".to_owned()).to_string(),
            "models page has an unreadable promotion note: GPT note",
            "an unreadable promotion note error names the note text"
        );
        assert_eq!(
            PageError::DuplicateModel("gpt-5.6-sol".to_owned()).to_string(),
            "models page lists model gpt-5.6-sol more than once",
            "a repeated model error names the model id that repeats"
        );
    }

    #[test]
    fn a_bad_promotion_note_fails_the_whole_page() {
        let wrong_rate = PAGE.replace("1.6× | `none`", "1.5× | `none`");
        assert!(
            matches!(
                parse_page(&wrong_rate, at(10, 12, 0)),
                Err(PageError::Note(_))
            ),
            "a promotion note with a wrong rate rejects the whole page"
        );
        let no_row = PAGE.replace("GPT-5.6 Sol<sup>†</sup>", "Other");
        assert!(
            matches!(parse_page(&no_row, at(10, 12, 0)), Err(PageError::Note(_))),
            "a promotion note whose model row is missing rejects the page"
        );
        assert!(
            matches!(
                parse_page("no table here", at(10, 12, 0)),
                Err(PageError::NoModels)
            ),
            "a page with no table at all reports no model rows"
        );
    }

    #[test]
    fn a_model_id_listed_twice_fails_the_page() {
        let doubled = format!("{PAGE}\n| Other | `gpt-5.6-sol` | 3× | `none` |");
        assert!(
            matches!(
                parse_page(&doubled, at(10, 12, 0)),
                Err(PageError::DuplicateModel(id)) if id == "gpt-5.6-sol"
            ),
            "a model id listed twice fails the page naming that id"
        );
    }

    #[test]
    fn a_name_listed_twice_fails_only_when_a_note_names_it() {
        let other = format!("{PAGE}\n| Other | `other-id` | 3× | `none` |");
        assert!(
            parse_page(&other, at(10, 12, 0)).is_ok(),
            "a repeated model name alone does not fail the page"
        );
        let copied = format!("{PAGE}\n| GPT-5.6 Sol | `gpt-5.6-sol-copy` | 1.6× | `none` |");
        assert!(
            matches!(parse_page(&copied, at(10, 12, 0)), Err(PageError::Note(_))),
            "a repeated model name fails the page when a note names it"
        );
    }

    #[test]
    fn promotion_rates_must_be_finite_and_positive() {
        for bad in ["NaN×", "inf×", "0×"] {
            let bad_note = PAGE.replace("bills at 1.6×", &format!("bills at {bad}"));
            assert!(
                matches!(
                    parse_page(&bad_note, at(10, 12, 0)),
                    Err(PageError::Note(_))
                ),
                "accepted note rate {bad}"
            );
            let bad_after = PAGE.replace("returns to 2×", &format!("returns to {bad}"));
            assert!(
                matches!(
                    parse_page(&bad_after, at(10, 12, 0)),
                    Err(PageError::Note(_))
                ),
                "accepted note return rate {bad}"
            );
        }
    }

    #[test]
    fn promotion_rate_matches_by_value_not_spelling() {
        let spelled = PAGE.replace("| 1.6× |", "| 1.60× |");
        let snapshot = parse_page(&spelled, at(10, 12, 0)).unwrap();
        assert_eq!(
            snapshot.models["gpt-5.6-sol"].rate, 1.6,
            "a rate written with extra zeros still reads as the same value"
        );
        assert!(
            snapshot.models["gpt-5.6-sol"].promo.is_some(),
            "the promotion is still read when the rate is respelled"
        );
    }

    #[test]
    fn list_keys_strip_fast_suffixes_only() {
        assert_eq!(
            list_key("gpt-6.1-sol-ultrafast"),
            Some("gpt-6.1-sol"),
            "an ultrafast suffix is stripped to the base list key"
        );
        assert_eq!(
            list_key("glm-5.2-fast"),
            Some("zai/glm-5.2"),
            "a fast suffix on glm maps to the zai-prefixed list key"
        );
        assert_eq!(list_key("gemini-helium"), Some("gemini/gemini-helium"));
        assert_eq!(list_key("kimi-k2.6"), Some("moonshot/kimi-k2.6"));
        assert_eq!(list_key("claude-opus-5-6"), Some("claude-opus-5-6"));
        assert_eq!(list_key("claude-sonnet-5-6"), Some("claude-sonnet-5-6"));
        assert_eq!(
            list_key("glm-5.3-flash"),
            Some("zai/glm-5.3-flash"),
            "a flash model keeps its own name as its list key"
        );
        assert_eq!(
            list_key("gpt-6.3-astra"),
            Some("gpt-6.3-astra"),
            "a new first-party GPT model maps to its list key"
        );
        assert_eq!(
            list_key("gpt-6.3-astra-fast"),
            Some("gpt-6.3-astra"),
            "a fast suffix on a new GPT model strips to the base list key"
        );
        assert_eq!(
            list_key("claude-fable-5.1"),
            Some("claude-fable-5-1"),
            "a dotted Claude id maps to the hyphenated first-party list key"
        );
        assert_eq!(
            list_key("muse-spark-1.2"),
            Some("meta/muse-spark-1.2"),
            "Muse Spark maps to the first-party Meta list key"
        );
        assert_eq!(
            list_key("muse-spark-1.3"),
            Some("meta/muse-spark-1.3"),
            "Muse Spark 1.3 maps to the first-party Meta list key"
        );
        assert_eq!(
            list_key("deepseek-v4.1-flash"),
            None,
            "an unknown model has no list key"
        );
    }

    /// The models page as the live source served it on 2026-12-13, unchanged.
    const RECORDED_PAGE: &str = include_str!("../tests/recorded/models-page.md");

    #[test]
    fn every_list_key_is_on_the_recorded_page_and_in_the_recorded_table() {
        // Models the page has dropped stay mapped so their old sessions keep pricing.
        const DROPPED_FROM_PAGE: [&str; 2] = ["glm-5.1", "kimi-k2.5"];
        let when = at(10, 25, 4);
        let prices = PriceBook::new(vec![
            crate::prices::parse_table(RECORDED_TABLE, when).unwrap(),
        ]);
        let page = parse_page(RECORDED_PAGE, when).unwrap();
        let mut ids = BTreeSet::new();
        for (id, key) in list_keys() {
            // `list_key` returns the first match, so a repeated ID would hide its second entry.
            assert!(ids.insert(id), "{id} is listed twice");
            assert_eq!(
                list_key(id),
                Some(key),
                "{id} maps to its expected list key"
            );
            assert!(
                page.models.contains_key(id) || DROPPED_FROM_PAGE.contains(&id),
                "{id} is not on the models page"
            );
            assert!(
                prices.exact_rate_at(key, when).is_some(),
                "{key} is not in the price table"
            );
        }
        assert_eq!(ids.len(), LIST_KEYS_TSV.lines().count());
    }

    #[test]
    fn promotion_notes_accept_abbreviated_months() {
        let date = note(
            "Promotional pricing. Model bills at 1× through Nov 22, 2026, then returns to 2×.",
        )
        .unwrap()
        .promo
        .through;
        assert_eq!(date, Date::new(2026, 11, 22).unwrap());
    }

    #[test]
    fn recorded_models_page_keeps_rates_and_promotions() {
        let snapshot = parse_page(RECORDED_PAGE, at(10, 25, 4)).unwrap();
        let sol = snapshot.models["gpt-5.6-sol"];
        assert_eq!(
            sol.rate, 2.0,
            "gpt-5.6-sol keeps its base rate from the recorded page"
        );
        assert_eq!(
            sol.promo, None,
            "a model whose promotion has ended has no promotion left"
        );
        let flash = snapshot.models["gemini-3.8-flash"];
        assert_eq!(
            flash.rate, 0.3,
            "the gemini flash model keeps its recorded base rate"
        );
        assert_eq!(
            flash.promo.map(|promo| promo.through),
            Date::new(2027, 1, 1).ok(),
            "the gemini flash promotion ends on the recorded date"
        );
        assert_eq!(
            snapshot.models["glm-5.2"].promo, None,
            "a model with no promotion on the page has none"
        );
    }

    #[test]
    fn promotions_end_on_a_utc_day_not_a_local_one() {
        let book = MultiplierBook::new(vec![page_snapshot(at(10, 1, 0))]);
        // 00:30 on Nov 22 at UTC-5 is 05:30 UTC on Nov 22, so the promotion still applies.
        let during = parse_timestamp("2026-11-22T00:30:00-05:00").unwrap();
        // 20:00 on Nov 22 at UTC-5 is 01:00 UTC on Nov 23, so the promotion has ended.
        let after = parse_timestamp("2026-11-22T20:00:00-05:00").unwrap();
        assert_eq!(
            book.multiplier_at("gpt-5.6-sol", during),
            Some(1.6),
            "a time still on the last UTC day gets the promotion rate"
        );
        assert_eq!(
            book.multiplier_at("gpt-5.6-sol", after),
            Some(2.0),
            "a time on the next UTC day gets the regular return rate"
        );
    }

    #[test]
    fn a_models_page_applies_from_its_exact_instant_with_an_offset() {
        let changed = PAGE.replace("0.56×", "0.6×");
        // 00:00 UTC on Oct 12 is 19:00 on Oct 11 at UTC-5.
        let newer = parse_page(&changed, parse_timestamp("2026-10-12T00:00:00Z").unwrap()).unwrap();
        let book = MultiplierBook::new(vec![page_snapshot(at(10, 1, 0)), newer]);

        let at_instant = parse_timestamp("2026-10-11T19:00:00-05:00").unwrap();
        let just_before = parse_timestamp("2026-10-11T18:59:59-05:00").unwrap();
        assert_eq!(
            book.multiplier_at("glm-5.2", at_instant),
            Some(0.6),
            "the new rate applies from the exact instant it takes effect"
        );
        assert_eq!(
            book.multiplier_at("glm-5.2", just_before),
            Some(0.56),
            "the old rate still applies one second before the change"
        );
    }

    #[test]
    fn snapshots_are_saved_only_when_a_multiplier_changes() {
        let dir = ScratchDir::new("multipliers-save");
        let first = page_snapshot(at(10, 12, 0));
        assert_eq!(
            save(&dir, &first).unwrap(),
            Refresh::Updated,
            "the first snapshot is saved as a new update"
        );
        assert_eq!(
            save(&dir, &page_snapshot(at(10, 13, 0))).unwrap(),
            Refresh::Unchanged,
            "a snapshot with the same multipliers is not saved again"
        );

        let changed = PAGE.replace("0.56×", "0.6×");
        let second = parse_page(&changed, at(10, 14, 0)).unwrap();
        assert_eq!(
            save(&dir, &second).unwrap(),
            Refresh::Updated,
            "a changed multiplier is saved as a new update"
        );
        let book = read(&dir).unwrap().book;
        assert!(
            !book.is_empty(),
            "a book loaded from saved snapshots is not empty"
        );
        assert_eq!(
            book.multiplier_at("glm-5.2", at(10, 13, 0)),
            Some(0.56),
            "the earlier saved rate still applies before the change"
        );
        assert_eq!(
            book.multiplier_at("glm-5.2", at(10, 15, 0)),
            Some(0.6),
            "the changed rate applies after the change time"
        );
    }

    #[test]
    fn multiplier_at_falls_back_to_neighbor_snapshots_when_model_is_absent() {
        let first = parse_page(
            "| Model | Model ID | Multiplier | Reasoning |\n| --- | --- | --- | --- |\n| Old | `old-m` | 0.5× | `off` |",
            at(10, 10, 0),
        )
        .unwrap();
        let second = parse_page(
            "| Model | Model ID | Multiplier | Reasoning |\n| --- | --- | --- | --- |\n| New | `new-m` | 1.5× | `off` |",
            at(10, 20, 0),
        )
        .unwrap();
        let book = MultiplierBook::new(vec![first, second]);
        assert_eq!(
            book.multiplier_at("new-m", at(10, 15, 0)),
            Some(1.5),
            "a model added in a later snapshot resolves for sessions started before that fetch"
        );
        assert_eq!(
            book.multiplier_at("old-m", at(10, 25, 0)),
            Some(0.5),
            "a retired model removed from a later snapshot resolves from the earlier snapshot"
        );
        assert_eq!(book.multiplier_at("missing", at(10, 15, 0)), None);
    }

    #[test]
    fn an_empty_book_is_empty() {
        assert!(
            MultiplierBook::default().is_empty(),
            "a new book with no snapshots is empty"
        );
    }

    #[test]
    fn unreadable_snapshots_are_named_and_the_rest_still_load() {
        let dir = ScratchDir::new("multipliers-skips");
        let _ = save(&dir, &page_snapshot(at(10, 12, 0))).unwrap();
        fs::write(dir.join("broken.json"), "[1, 2").unwrap();
        fs::write(dir.join("wrong-shape.json"), r#"{"fetched": "x"}"#).unwrap();

        let loaded = read(&dir).unwrap();
        assert_eq!(
            loaded.skipped,
            ["broken.json", "wrong-shape.json"],
            "unreadable snapshot files are reported by file name"
        );
        assert_eq!(
            loaded.book.multiplier_at("glm-5.2", at(10, 13, 0)),
            Some(0.56),
            "the readable snapshot still loads after bad ones are skipped"
        );
    }

    #[test]
    fn rows_need_a_positive_finite_multiplier() {
        assert_eq!(
            model_row("| X | `x` | 0.5× | `none` |"),
            Some(("X", "x", 0.5)),
            "a row with a positive finite multiplier is read"
        );
        assert_eq!(
            model_row("| X | `x` | 0× | `none` |"),
            None,
            "a row with a zero multiplier is rejected"
        );
        assert_eq!(
            model_row("| X | `x` | inf× | `none` |"),
            None,
            "a row with an infinite multiplier is rejected"
        );
        assert_eq!(
            model_row("| X | `x` | NaN× | `none` |"),
            None,
            "a row with a NaN multiplier is rejected"
        );
    }

    #[test]
    fn a_saved_snapshot_with_a_bad_multiplier_or_no_models_is_not_read() {
        let good = page_snapshot(at(10, 12, 0)).to_json();
        let mut zero = good.clone();
        zero["models"]["glm-5.2"]["rate"] = json!(0.0);
        assert_eq!(
            Snapshot::from_json(&zero),
            None,
            "a saved snapshot with a zero multiplier is not read"
        );
        let mut promo = good.clone();
        promo["models"]["gpt-5.6-sol"]["promo"]["after"] = json!(-2.0);
        assert_eq!(
            Snapshot::from_json(&promo),
            None,
            "a saved snapshot with a negative promotion rate is not read"
        );
        let mut empty = good;
        empty["models"] = json!({});
        assert_eq!(
            Snapshot::from_json(&empty),
            None,
            "a saved snapshot with no models is not read"
        );
    }

    #[test]
    fn snapshots_round_trip_through_json() {
        let original = page_snapshot(at(10, 12, 0));
        assert_eq!(
            Snapshot::from_json(&original.to_json()).unwrap(),
            original,
            "a snapshot survives a JSON round trip unchanged"
        );
    }

    proptest! {
        #[test]
        fn parse_page_never_panics(text in ".*") {
            let _ = parse_page(&text, at(10, 12, 0));
        }

        #[test]
        fn a_page_row_only_yields_positive_finite_multipliers(rate in "[-+0-9.eEinfNa]{0,8}") {
            let page = format!("| Model | `m` | {rate}× | `none` |");
            if let Ok(snapshot) = parse_page(&page, at(10, 12, 0)) {
                for multiplier in snapshot.models.values() {
                    prop_assert!(multiplier.rate.is_finite() && multiplier.rate > 0.0);
                }
            }
        }

        #[test]
        fn saved_snapshots_read_back_unchanged(
            fetched_secs in 1_700_000_000i64..1_900_000_000,
            models in prop::collection::btree_map(
                "[a-z][a-z0-9.-]{0,10}",
                (0.001f64..1000.0, prop::option::of((0i64..2000, 0.001f64..1000.0))),
                1..6,
            ),
        ) {
            let snapshot = Snapshot {
                fetched: Timestamp::new(fetched_secs, 0).unwrap(),
                models: models
                    .into_iter()
                    .map(|(id, (rate, promo))| {
                        let promo = promo.map(|(days, after)| Promo {
                            through: Date::new(2026, 1, 1).unwrap()
                                + jiff::Span::new().days(days),
                            after,
                        });
                        (id, Multiplier { rate, promo })
                    })
                    .collect(),
            };
            prop_assert_eq!(Snapshot::from_json(&snapshot.to_json()), Some(snapshot));
        }
    }
}
