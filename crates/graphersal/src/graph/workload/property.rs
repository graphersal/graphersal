//! The workload report as a value ([`WorkloadReport::to_property`]): the one form every front
//! end shows (the session's and the MCP tool's JSON, the REPL, Python's dict), so that they all
//! carry the same keys. Keys are snake_case; figures are integers (`_us` durations in microseconds, instants RFC 3339 UTC).

use super::{Counters, JobRunRecord, SeriesKind, SeriesTotals, WorkloadReport};
use crate::value::{ElementProperty, PropertyMap};

/// An integer figure (saturated at `i64::MAX`).
fn int(value: u64) -> ElementProperty {
    ElementProperty::from(i64::try_from(value).unwrap_or(i64::MAX))
}

/// An instant (microseconds since the Unix epoch) as an RFC 3339 UTC string ending in `Z` (a
/// fraction of up to six digits only when it is not zero): the one time form of the reports.
pub(crate) fn instant_text(micros: i64) -> String {
    let days = micros.div_euclid(crate::value::temporal::civil::MICROS_PER_DAY);
    let rest = micros.rem_euclid(crate::value::temporal::civil::MICROS_PER_DAY);
    let (year, month, day) =
        crate::value::temporal::civil::civil_from_days(i32::try_from(days).unwrap_or(0));
    let (secs, sub) = (rest / 1_000_000, rest % 1_000_000);
    let fraction = if sub == 0 {
        String::new()
    } else {
        format!(".{sub:06}").trim_end_matches('0').to_string()
    };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// An instant as a value.
pub(crate) fn instant(micros: i64) -> ElementProperty {
    ElementProperty::from(instant_text(micros))
}

fn text(value: &str) -> ElementProperty {
    ElementProperty::from(value)
}

fn object(map: PropertyMap) -> ElementProperty {
    ElementProperty::Object(Box::new(map))
}

fn counters(c: &Counters) -> ElementProperty {
    let mut map = PropertyMap::default();
    map.insert("count", int(c.count));
    map.insert("failed", int(c.failed));
    map.insert("items", int(c.items));
    map.insert("total_us", int(c.total_micros));
    map.insert("max_us", int(c.max_micros));
    object(map)
}

fn windows(map: &mut PropertyMap, series: &SeriesTotals, history: bool) {
    map.insert("channel", text(series.key.channel.name()));
    map.insert("last_hour", counters(&series.last_hour));
    map.insert("last_two_days", counters(&series.last_two_days));
    map.insert("last_ninety_days", counters(&series.last_ninety_days));
    if history {
        let buckets = series
            .history
            .iter()
            .map(|bucket| {
                let mut map = PropertyMap::default();
                map.insert("start", instant(bucket.start));
                let c = &bucket.counters;
                map.insert("count", int(c.count));
                map.insert("failed", int(c.failed));
                map.insert("items", int(c.items));
                map.insert("total_us", int(c.total_micros));
                map.insert("max_us", int(c.max_micros));
                object(map)
            })
            .collect();
        map.insert("history", ElementProperty::Array(buckets));
    }
}

fn last_run(run: Option<&JobRunRecord>) -> ElementProperty {
    let Some(run) = run else {
        return ElementProperty::Null;
    };
    let mut map = PropertyMap::default();
    map.insert("started_at", instant(run.started_at));
    map.insert("duration_us", int(run.micros));
    map.insert(
        "error",
        run.error.as_deref().map_or(ElementProperty::Null, text),
    );
    object(map)
}

impl WorkloadReport {
    /// The report as a map: `level`; `queries` (`query` = the fingerprint), most total time in
    /// the last 90 days first; `properties` (`element`, `label`, `key`, `access`; `null` element
    /// or label = not stated by the plan); `locks` (`lock`); `jobs` (`name`, `last_run`); every
    /// series row with its `channel` and the windows `last_hour` / `last_two_days` /
    /// `last_ninety_days` (`count`, `failed`, `items`, `total_us`, `max_us`). A report
    /// with history ([`WorkloadStats::report_with_history`](super::WorkloadStats::report_with_history))
    /// adds `history_tier` (`minutes`, `hours`, `days`) and to every row `history`: its buckets,
    /// oldest first, only those with something counted, each `{start, count, failed, items,
    /// total_us, max_us}` (`start` an RFC 3339 UTC instant).
    pub fn to_property(&self) -> ElementProperty {
        let history = self.history.is_some();
        let mut series: Vec<&SeriesTotals> = self.series.iter().collect();
        series.sort_by(|a, b| {
            b.last_ninety_days
                .total_micros
                .cmp(&a.last_ninety_days.total_micros)
                .then_with(|| a.key.cmp(&b.key))
        });
        let (mut queries, mut properties, mut locks, mut jobs) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for row in series {
            let mut map = PropertyMap::default();
            match &row.key.kind {
                SeriesKind::Query(query) => {
                    map.insert("query", text(query));
                    windows(&mut map, row, history);
                    queries.push(object(map));
                }
                SeriesKind::Property(property) => {
                    map.insert(
                        "element",
                        property
                            .element
                            .map_or(ElementProperty::Null, |e| text(e.as_str())),
                    );
                    map.insert(
                        "label",
                        property
                            .label
                            .as_deref()
                            .map_or(ElementProperty::Null, text),
                    );
                    map.insert("key", text(&property.key));
                    map.insert("access", text(property.access.name()));
                    windows(&mut map, row, history);
                    properties.push(object(map));
                }
                SeriesKind::Lock(lock) => {
                    map.insert("lock", text(lock));
                    windows(&mut map, row, history);
                    locks.push(object(map));
                }
                SeriesKind::Job(name) => {
                    map.insert("name", text(name));
                    windows(&mut map, row, history);
                    let run = self
                        .jobs
                        .iter()
                        .find(|(job, _)| job == name.as_str())
                        .map(|(_, run)| run);
                    map.insert("last_run", last_run(run));
                    jobs.push(object(map));
                }
            }
        }
        let mut map = PropertyMap::default();
        map.insert("level", text(self.level.name()));
        if let Some(tier) = self.history {
            map.insert("history_tier", text(tier.name()));
        }
        map.insert("queries", ElementProperty::Array(queries));
        map.insert("properties", ElementProperty::Array(properties));
        map.insert("locks", ElementProperty::Array(locks));
        map.insert("jobs", ElementProperty::Array(jobs));
        object(map)
    }

    /// [`Self::to_property`] as JSON text.
    pub fn to_json(&self) -> String {
        crate::value::physical::to_json_text(&self.to_property()).unwrap_or_default()
    }
}
