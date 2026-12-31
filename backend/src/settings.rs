use crate::Store;
use crate::database::DatabaseKind;
use crate::rollup;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use sqlx::Row;

/// Admission and timeout limits share validation with snapshot loading.
#[derive(Clone, Copy)]
pub(crate) struct NetworkLimit {
    name: &'static str,
    min: u64,
    default: u64,
    max: u64,
}

pub(crate) const INBOUND_MAX_CONNECTIONS: NetworkLimit = NetworkLimit {
    name: "inbound_max_connections",
    min: 1,
    default: 512,
    max: 65_535,
};
pub(crate) const INBOUND_HEADER_TIMEOUT: NetworkLimit = NetworkLimit {
    name: "inbound_header_timeout_seconds",
    min: 5,
    default: 30,
    max: 120,
};
pub(crate) const REALTIME_IDLE_PROBE: NetworkLimit = NetworkLimit {
    name: "realtime_idle_probe_seconds",
    min: 15,
    default: 60,
    max: 600,
};
pub(crate) const REALTIME_PONG_GRACE: NetworkLimit = NetworkLimit {
    name: "realtime_pong_grace_seconds",
    min: 5,
    default: 30,
    max: 120,
};
pub(crate) const REALTIME_WRITE_TIMEOUT: NetworkLimit = NetworkLimit {
    name: "realtime_write_timeout_seconds",
    min: 10,
    default: 120,
    max: 600,
};
const NETWORK_LIMITS: &[NetworkLimit] = &[
    INBOUND_MAX_CONNECTIONS,
    INBOUND_HEADER_TIMEOUT,
    REALTIME_IDLE_PROBE,
    REALTIME_PONG_GRACE,
    REALTIME_WRITE_TIMEOUT,
];

impl NetworkLimit {
    fn parse(self, value: &Value) -> Option<u64> {
        value.as_u64().filter(|n| (self.min..=self.max).contains(n))
    }

    pub(crate) fn read(self, settings: &std::collections::HashMap<String, Value>) -> u64 {
        let Some(value) = settings.get(self.name) else {
            return self.default;
        };
        self.parse(value).unwrap_or_else(|| {
            eprintln!("Invalid {}, using default {}", self.name, self.default);
            self.default
        })
    }
}

/// (key, inclusive maximum); minimum is always 1. `max_attempts` is validated
/// separately because 0 is legal there (unlimited retries).
const NUMERIC_SETTINGS: &[(&str, u64)] = &[
    ("connect_timeout_seconds", 60),
    ("first_byte_timeout_seconds", 600),
    ("stream_idle_timeout_seconds", 600),
    ("retry_after_cap_seconds", 60),
    ("key_login_max_failed", KEY_LOGIN_MAX_FAILED_MAX),
];
/// Failed key-login attempts (`key_login.rs`) one client address may make
/// inside the limiter's window. An absent setting means the default.
pub const KEY_LOGIN_MAX_FAILED_DEFAULT: u64 = 5;
pub const KEY_LOGIN_MAX_FAILED_MAX: u64 = 100;
/// Analytics/usage periods share one window contract: `[from, to)` UTC
/// boundaries in the SAME `CUTOFF_FORMAT` shape `requests.created_at` uses, so
/// the SQL predicates are plain lexicographic comparisons against bound
/// values. `bucket_seconds` is the bucket size shared by both `analytics.series`
/// and `usage/series` (hourly for spans ≤ 24 hours, daily otherwise);
/// `previous` is the immediately preceding comparison window — the equal
/// length span for sliding/custom windows, the same calendar segment before
/// it for calendar periods (`today` compares against yesterday, not against
/// the elapsed hours so far). `all` has neither bounds nor a previous window.
pub(crate) struct PeriodWindow {
    pub from: Option<String>,
    pub to: Option<String>,
    pub previous: Option<(String, String)>,
    pub bucket_seconds: i64,
}
fn cutoff(time: DateTime<Utc>) -> String {
    // Round UP to the next whole second: `begin_request` writes fractional
    // RFC3339 (`…31.123+00:00`), which sorts AFTER a same-second whole
    // cutoff; a truncated `to` bound would drop every fresh row.
    let rounded = if time.timestamp_subsec_nanos() > 0 {
        time + Duration::seconds(1)
    } else {
        time
    };
    rounded.format(CUTOFF_FORMAT).to_string()
}
/// Lower (`>=`) bounds truncate to the whole second instead: flooring keeps
/// every fractional row of the bound's own second inside the window, and a
/// sub-second custom span never collapses to `from == to` (an empty window).
/// Adjacent windows share the same floored instant, so no gap or overlap.
fn cutoff_floor(time: DateTime<Utc>) -> String {
    time.format(CUTOFF_FORMAT).to_string()
}
/// UTC midnight of `time`'s day.
fn day_start(time: DateTime<Utc>) -> DateTime<Utc> {
    Utc.from_utc_datetime(&time.date_naive().and_hms_opt(0, 0, 0).unwrap())
}
/// The first day of `time`'s month.
fn month_start(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap()
}
/// The first day of the month before `date`'s month.
fn previous_month_start(date: NaiveDate) -> NaiveDate {
    if date.month() == 1 {
        NaiveDate::from_ymd_opt(date.year() - 1, 12, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(date.year(), date.month() - 1, 1).unwrap()
    }
}
fn at_midnight(date: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
}
/// Sliding window ending now, with the preceding equal-length comparison span.
fn sliding(now: DateTime<Utc>, span: Duration, bucket_seconds: i64) -> PeriodWindow {
    let from = now - span;
    PeriodWindow {
        from: Some(cutoff_floor(from)),
        to: Some(cutoff(now)),
        previous: Some((cutoff_floor(from - span), cutoff_floor(from))),
        bucket_seconds,
    }
}
/// Bounded calendar/custom window `[from, to)` with an explicit comparison span.
fn bounded(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    previous: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> PeriodWindow {
    let hourly = to - from <= Duration::hours(24);
    PeriodWindow {
        from: Some(cutoff_floor(from)),
        to: Some(cutoff(to)),
        previous: previous.map(|(a, b)| (cutoff_floor(a), cutoff_floor(b))),
        bucket_seconds: if hourly { 3600 } else { 86400 },
    }
}
pub(crate) fn period_window(
    period: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<PeriodWindow, String> {
    let now = Utc::now();
    if period == "custom" {
        let (from, to) = match (from, to) {
            (Some(from), Some(to)) => (from, to),
            _ => return Err("custom period requires from and to".into()),
        };
        let parse = |raw: &str| {
            DateTime::parse_from_rfc3339(raw)
                .map(|time| time.with_timezone(&Utc))
                .map_err(|_| "from and to must be ISO 8601 timestamps".to_string())
        };
        let from = parse(from)?;
        let to = parse(to)?;
        if to <= from {
            return Err("to must be after from".into());
        }
        let span = to - from;
        if span > Duration::days(366) {
            return Err("custom period span must not exceed 366 days".into());
        }
        return Ok(bounded(from, to, Some((from - span, from))));
    }
    if from.is_some() || to.is_some() {
        return Err("from and to require period=custom".into());
    }
    let today = day_start(now);
    match period {
        "24 hours" => Ok(sliding(now, Duration::hours(24), 3600)),
        "7 days" => Ok(sliding(now, Duration::days(7), 86400)),
        "30 days" => Ok(sliding(now, Duration::days(30), 86400)),
        "90 days" => Ok(sliding(now, Duration::days(90), 86400)),
        "today" => Ok(bounded(
            today,
            now,
            Some((today - Duration::days(1), today)),
        )),
        "yesterday" => Ok(bounded(
            today - Duration::days(1),
            today,
            Some((today - Duration::days(2), today - Duration::days(1))),
        )),
        "this week" => {
            // Weeks start on Monday (UTC, like every bucket key).
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            Ok(bounded(
                monday,
                now,
                Some((monday - Duration::days(7), monday)),
            ))
        }
        "last week" => {
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            Ok(bounded(
                monday - Duration::days(7),
                monday,
                Some((monday - Duration::days(14), monday - Duration::days(7))),
            ))
        }
        "this month" => {
            let first = at_midnight(month_start(now.date_naive()));
            Ok(bounded(
                first,
                now,
                Some((at_midnight(previous_month_start(now.date_naive())), first)),
            ))
        }
        "last month" => {
            let first = month_start(now.date_naive());
            let previous = previous_month_start(now.date_naive());
            Ok(bounded(
                at_midnight(previous),
                at_midnight(first),
                Some((
                    at_midnight(previous_month_start(previous)),
                    at_midnight(previous),
                )),
            ))
        }
        "all" => Ok(PeriodWindow {
            from: None,
            to: None,
            previous: None,
            bucket_seconds: 86400,
        }),
        _ => Err("unsupported analytics period".into()),
    }
}
/// Time predicates over one `created_at`-shaped column, with the bound values
/// in bind order. Both bounds use `CUTOFF_FORMAT` strings (see `PeriodWindow`).
fn window_predicates(window: &PeriodWindow, column: &str) -> (Vec<String>, Vec<String>) {
    let mut predicates = Vec::new();
    let mut binds = Vec::new();
    if let Some(from) = &window.from {
        predicates.push(format!("{column} >= ?"));
        binds.push(from.clone());
    }
    if let Some(to) = &window.to {
        predicates.push(format!("{column} < ?"));
        binds.push(to.clone());
    }
    (predicates, binds)
}
/// `WHERE` clause for a predicate list (empty when unbounded/unfiltered).
fn where_clause(predicates: &[String]) -> String {
    if predicates.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", predicates.join(" AND "))
    }
}
/// ` AND …` continuation appended after an existing `WHERE` condition.
pub(crate) fn and_clause(predicates: &[String]) -> String {
    if predicates.is_empty() {
        String::new()
    } else {
        format!(" AND {}", predicates.join(" AND "))
    }
}
/// Fixed predicates first, then the window/key predicates, in bind order.
fn concat_predicates(fixed: &[&str], rest: &[String]) -> Vec<String> {
    fixed
        .iter()
        .map(|predicate| predicate.to_string())
        .chain(rest.iter().cloned())
        .collect()
}
/// Binds the window/key values in order. Cutoffs bind as `CUTOFF_FORMAT`
/// text; numeric ids MUST bind as integers — SQLite applies column affinity
/// to the column side only, so a TEXT bind against `client_key_id INTEGER`
/// would compare `3 = '3'` as false and silently zero every key filter.
fn bind_strings<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>,
    values: &'q [String],
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    for value in values {
        match value.parse::<i64>() {
            Ok(number) => query = query.bind(number),
            Err(_) => query = query.bind(value),
        }
    }
    query
}
/// Portable hour/day bucket key for an RFC3339 `created_at` TEXT column.
/// chrono's `to_rfc3339` always starts with `YYYY-MM-DDTHH:MM:SS`, so a
/// prefix plus a fixed suffix yields EXACTLY the keys `strftime` produced
/// (`%Y-%m-%dT%H:00:00Z` / `%Y-%m-%dT00:00:00Z`) without any per-driver
/// date parsing. `||` is concatenation on SQLite and PostgreSQL; MySQL needs
/// `CONCAT` (`||` is logical OR there unless PIPES_AS_CONCAT is set).
pub(crate) fn bucket_key(kind: DatabaseKind, column: &str, bucket_seconds: i64) -> String {
    let (prefix_len, suffix) = if bucket_seconds == 3600 {
        (13, ":00:00Z")
    } else {
        (10, "T00:00:00Z")
    };
    match kind {
        DatabaseKind::MySql => format!("CONCAT(SUBSTR({column}, 1, {prefix_len}), '{suffix}')"),
        DatabaseKind::Sqlite | DatabaseKind::Postgres => {
            format!("SUBSTR({column}, 1, {prefix_len}) || '{suffix}'")
        }
    }
}
/// `SUM(...)` aggregate guaranteed to decode as `i64`. MySQL widens integer
/// sums to DECIMAL and PostgreSQL sums a `BIGINT` column to NUMERIC; sqlx's
/// Any driver cannot decode either binary format into `i64`, so non-SQLite
/// dialects pin the result back to an integer. SQLite's sum stays untouched.
pub(crate) fn int_sum(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::Sqlite => format!("COALESCE(SUM({expression}), 0)"),
        DatabaseKind::Postgres => format!("CAST(COALESCE(SUM({expression}), 0) AS BIGINT)"),
        DatabaseKind::MySql => format!("CAST(COALESCE(SUM({expression}), 0) AS SIGNED)"),
    }
}
/// `AVG(...)` aggregate guaranteed to decode as `f64`. PostgreSQL averages
/// integers into NUMERIC and MySQL into DECIMAL; sqlx's Any driver cannot
/// decode either into `f64`, so non-SQLite dialects cast to a double.
fn avg_f64(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::Sqlite => format!("AVG({expression})"),
        DatabaseKind::Postgres => format!("CAST(AVG({expression}) AS DOUBLE PRECISION)"),
        DatabaseKind::MySql => format!("CAST(AVG({expression}) AS DOUBLE)"),
    }
}
/// The `window` echo every period-scoped response carries so the console reads
/// the actual boundaries instead of re-deriving them from the period string.
fn window_json(window: &PeriodWindow) -> serde_json::Value {
    serde_json::json!({
        "from": window.from,
        "to": window.to,
        "bucket_seconds": window.bucket_seconds,
    })
}
/// The serving attempt's provider/model, resolved once per request row.
pub(crate) const SERVED_PROVIDER: &str = "(SELECT a.provider_id FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
pub(crate) const SERVED_MODEL: &str = "(SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
/// Whether the request reached a serving upstream attempt. A hard-deleted
/// provider keeps its attempt row but clears `provider_id`, so `SERVED_PROVIDER`
/// alone cannot tell deleted-channel history from a request that never selected
/// a channel (or one that only carries a request-level diagnostic).
pub(crate) const SERVED_ATTEMPT: &str = "EXISTS (SELECT 1 FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming'))";
/// The request-level row written when the configured attempt budget stops the
/// walk has a NULL provider on purpose: it is a budget diagnostic, not a real
/// channel attempt, even though both now share the NULL `provider_id` group.
/// Real attempt errors start with the failing stage or upstream status, never
/// with this message.
pub(crate) const BUDGET_DIAGNOSTIC_PREFIX: &str = "attempt budget exhausted";
/// In-flight requests (`pending`/`routing`) carry zero accounting and a
/// `streaming` attempt placeholder. Usage, provider health and the live lanes
/// exclude them entirely (`NOT_IN_FLIGHT`); analytics totals keep counting
/// them as arrivals (a live card is a real request), but their zero latency
/// never enters a mean and they stay unpriced until the terminal outcome.
pub(crate) const NOT_IN_FLIGHT: &str = "r.status NOT IN ('pending', 'routing')";
/// `requests.created_at` is stored as chrono RFC3339 (`…T…+00:00`). Window
/// cutoffs must use the SAME shape: `datetime('now', ?)` yields a
/// space-separated string, and `'T' > ' '` makes every same-day row compare
/// greater than ANY such cutoff — a 60-second window would silently admit the
/// whole UTC day. With matching formats the lexicographic order IS the time
/// order.
pub(crate) const CUTOFF_FORMAT: &str = "%Y-%m-%dT%H:%M:%S+00:00";
/// One row of the key-login panel's recent-requests list (`key_login.rs`):
/// a restricted projection of the request log — the request's own id, time,
/// model, status, latency, tokens and cost. Never the provider, client
/// address, user agent, key name, bodies or upstream errors: the panel is
/// the key holder's read-only view of their own traffic, not the operator's
/// request log.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KeyRecentRequest {
    pub id: String,
    pub created_at: String,
    pub model: String,
    pub status: String,
    pub latency_ms: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
}
/// Identity expression, row filter and label key for one usage dimension.
/// Grouping is by identity, never by display name: `client_keys.name` has no
/// unique constraint, so two keys named alike stay two billing subjects.
pub(crate) fn usage_group(group_by: &str) -> Result<(String, String, &'static str), String> {
    match group_by {
        "key" => Ok((
            "r.client_key_id".to_string(),
            format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
            "key",
        )),
        "route" => Ok((
            "r.route".to_string(),
            format!(
                "r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND r.route IS NOT NULL AND r.route != ''"
            ),
            "route",
        )),
        // `SERVED_PROVIDER` is NULL both for a provider that was hard-deleted
        // (the attempt row survives with its provider_id cleared) and for a
        // request with no serving attempt. Require the real serving attempt so
        // deleted-channel history stays in the NULL "(deleted provider)" group
        // while never-selected / diagnostic-only requests stay out.
        "provider" => Ok((
            SERVED_PROVIDER.to_string(),
            format!("r.status = 'success' AND {SERVED_ATTEMPT}"),
            "provider",
        )),
        "model" => Ok((
            format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL})"),
            format!(
                "r.status = 'success' AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''"
            ),
            "model",
        )),
        // The upstream name actually served (after rewriting/failover), never
        // the client-requested alias. Failed requests have no serving attempt
        // and stay out of this dimension, like `model`/`provider`.
        "upstream_model" => Ok((
            SERVED_MODEL.to_string(),
            format!("r.status = 'success' AND COALESCE({SERVED_MODEL}, '') != ''"),
            "upstream_model",
        )),
        "client" => Ok((
            "COALESCE(r.user_agent, '')".to_string(),
            format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
            "client",
        )),
        _ => Err("group_by must be key, route, provider, model, upstream_model or client".into()),
    }
}
/// Sections `GET /analytics?fields=…` may select. Omitted sections are not
/// computed and do not appear in the response; `window` is always present.
pub const ANALYTICS_SECTIONS: &[&str] = &[
    "totals",
    "previous_totals",
    "series",
    "by_model",
    "by_provider",
    "by_provider_series",
    "by_route",
    "coverage",
];

/// Which sections of the analytics response one read computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnalyticsSections {
    pub totals: bool,
    pub previous_totals: bool,
    pub series: bool,
    pub by_model: bool,
    pub by_provider: bool,
    pub by_provider_series: bool,
    pub by_route: bool,
    pub coverage: bool,
}

impl AnalyticsSections {
    pub const ALL: Self = Self {
        totals: true,
        previous_totals: true,
        series: true,
        by_model: true,
        by_provider: true,
        by_provider_series: true,
        by_route: true,
        coverage: true,
    };

    const NONE: Self = Self {
        totals: false,
        previous_totals: false,
        series: false,
        by_model: false,
        by_provider: false,
        by_provider_series: false,
        by_route: false,
        coverage: false,
    };

    /// Comma-separated section names; duplicates are fine, an empty token or an
    /// unknown name is an error.
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut sections = Self::NONE;
        for raw in list.split(',') {
            let name = raw.trim();
            if !ANALYTICS_SECTIONS.contains(&name) {
                return Err(format!("unknown analytics section '{name}'"));
            }
            match name {
                "totals" => sections.totals = true,
                "previous_totals" => sections.previous_totals = true,
                "series" => sections.series = true,
                "by_model" => sections.by_model = true,
                "by_provider" => sections.by_provider = true,
                "by_provider_series" => sections.by_provider_series = true,
                "by_route" => sections.by_route = true,
                "coverage" => sections.coverage = true,
                // Every `ANALYTICS_SECTIONS` name has an arm above.
                _ => unreachable!("unknown analytics section passed the name check"),
            }
        }
        Ok(sections)
    }

    /// Cache-key fingerprint: the selected names in canonical order.
    pub fn key(&self) -> String {
        let mut names = Vec::new();
        for (name, on) in [
            ("totals", self.totals),
            ("previous_totals", self.previous_totals),
            ("series", self.series),
            ("by_model", self.by_model),
            ("by_provider", self.by_provider),
            ("by_provider_series", self.by_provider_series),
            ("by_route", self.by_route),
            ("coverage", self.coverage),
        ] {
            if on {
                names.push(name);
            }
        }
        names.join(",")
    }
}

impl Store {
    pub(crate) async fn normalization_settings(
        tx: &mut crate::database::DatabaseTransaction<'_>,
    ) -> Result<std::collections::HashMap<String, Value>, String> {
        let rows = sqlx::query("SELECT key, value FROM workspace_settings WHERE key IN (?, ?, ?)")
            .bind(crate::normalize::PREFIXES_KEY)
            .bind(crate::normalize::SUFFIXES_KEY)
            .bind(crate::normalize::MAPPINGS_KEY)
            .fetch_all(tx)
            .await
            .map_err(|e| e.to_string())?;
        let mut settings = std::collections::HashMap::new();
        for row in rows {
            settings.insert(
                row.get::<String, _>("key"),
                serde_json::from_str::<Value>(row.get("value")).map_err(|e| e.to_string())?,
            );
        }
        Ok(settings)
    }

    pub async fn set_setting(&self, key: &str, value: &Value) -> Result<(), String> {
        self.set_settings_batch(&std::collections::HashMap::from([(
            key.to_string(),
            value.clone(),
        )]))
        .await
    }
    /// Validates and writes a whole settings PATCH under one write lock.
    /// Cross-key normalization rules use the latest committed values, merged
    /// with the entire batch; intermediate single-key states never escape.
    pub async fn set_settings_batch(
        &self,
        entries: &std::collections::HashMap<String, Value>,
    ) -> Result<(), String> {
        for (key, value) in entries {
            Self::validate_setting(key, value)?;
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        if entries
            .keys()
            .any(|key| crate::normalize::is_normalize_key(key))
        {
            let mut merged = Self::normalization_settings(&mut tx).await?;
            for (key, value) in entries {
                if crate::normalize::is_normalize_key(key) {
                    merged.insert(key.clone(), value.clone());
                }
            }
            crate::normalize::validate(&crate::normalize::rules_from_settings(&merged)?)?;
        }
        for (key, value) in entries {
            sqlx::query("INSERT INTO workspace_settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
                .bind(key)
                .bind(value.to_string())
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Per-key value contract shared by `set_setting` and `set_settings_batch`.
    /// Cross-key normalization is checked by `set_settings_batch` after taking
    /// the transaction's write lock and merging the final candidate set.
    fn validate_setting(key: &str, value: &Value) -> Result<(), String> {
        if let Some(limit) = NETWORK_LIMITS.iter().find(|limit| limit.name == key) {
            return limit.parse(value).map(|_| ()).ok_or_else(|| {
                format!(
                    "{key} must be an integer between {} and {}",
                    limit.min, limit.max
                )
            });
        }
        if ![
            "connect_timeout_seconds",
            "first_byte_timeout_seconds",
            "stream_idle_timeout_seconds",
            "max_attempts",
            "retry_after_cap_seconds",
            "key_login_max_failed",
            "provider_monitor_interval_seconds",
            "provider_monitor_timeout_seconds",
            "provider_monitor_failure_threshold",
            "provider_monitor_recovery_threshold",
            "provider_monitor_exempt_status_codes",
            "privacy_enabled",
            "privacy_action",
            "privacy_restore",
            "privacy_kinds",
            "privacy_allowlist",
            "privacy_custom_rules",
            "log_bodies",
            "retry_empty_stream",
            "anthropic_fake_stream",
            "normalize_text_tool_calls",
            "body_retention_days",
            "stats_retention_days",
            "model_normalize_router_prefixes",
            "model_normalize_functional_suffixes",
            "model_normalize_explicit_mappings",
            "ai_pool_enabled",
            "mcp_server_enabled",
            "proxy_pool_enabled",
            "require_totp_for_key_copy",
            "sing_box_path",
            "update_mirrors",
            "workspace_name",
            "gateway_deployment",
            "gateway_protocol",
            "gateway_host",
            "gateway_port",
            "shared_theme_enabled",
            "shared_theme_skin",
            "shared_theme_mode",
            "shared_theme_accent",
            "shared_theme_log_style",
            "shared_theme_nav_layout",
            "shared_theme_sidebar_width",
        ]
        .contains(&key)
        {
            return Err("unsupported workspace setting".into());
        }
        crate::privacy::validate_setting(key, value)?;
        // Range contract shared with snapshot::bounded_seconds so a persisted
        // value can never disagree with what the runtime would accept.
        if let Some((_, max)) = NUMERIC_SETTINGS.iter().find(|(name, _)| *name == key) {
            match value.as_u64() {
                Some(number) if (1..=*max).contains(&number) => {}
                _ => return Err(format!("{key} must be an integer between 1 and {max}")),
            }
        }
        // 0 = unlimited: the failover loop walks every candidate in rounds
        // until one succeeds. Range contract shared with snapshot.rs.
        if key == "max_attempts" {
            match value.as_u64() {
                Some(number) if number <= 64 => {}
                _ => {
                    return Err(
                        "max_attempts must be an integer between 0 and 64 (0 = unlimited)".into(),
                    );
                }
            }
        }
        // Retention also allows 0: keep forever. `body_retention_days` keeps
        // the request details, `stats_retention_days` the hourly statistics.
        if key == "body_retention_days" || key == "stats_retention_days" {
            match value.as_u64() {
                Some(number) if number <= 3650 => {}
                _ => {
                    return Err(format!("{key} must be an integer between 0 and 3650"));
                }
            }
        }
        let monitor_range = match key {
            "provider_monitor_interval_seconds" => Some((5, 86_400)),
            "provider_monitor_timeout_seconds" => Some((1, 120)),
            "provider_monitor_failure_threshold" | "provider_monitor_recovery_threshold" => {
                Some((1, 10))
            }
            _ => None,
        };
        if let Some((minimum, maximum)) = monitor_range {
            match value.as_u64() {
                Some(number) if (minimum..=maximum).contains(&number) => {}
                _ => {
                    return Err(format!(
                        "{key} must be an integer between {minimum} and {maximum}"
                    ));
                }
            }
        }
        if key == "provider_monitor_exempt_status_codes" {
            let Some(codes) = value.as_array() else {
                return Err("provider_monitor_exempt_status_codes must be an array".into());
            };
            if codes.iter().any(|code| {
                !code
                    .as_u64()
                    .is_some_and(|number| (100..=599).contains(&number))
            }) {
                return Err(
                    "provider_monitor_exempt_status_codes must contain HTTP codes between 100 and 599".into(),
                );
            }
        }
        // The MCP switch is a plain boolean: a string like "false" must never be
        // read back as truthy by the server-side check.
        if matches!(
            key,
            "mcp_server_enabled"
                | "retry_empty_stream"
                | "anthropic_fake_stream"
                | "normalize_text_tool_calls"
                | "require_totp_for_key_copy"
        ) && !value.is_boolean()
        {
            return Err(format!("{key} must be a boolean"));
        }
        if key == "proxy_pool_enabled" && !value.is_boolean() {
            return Err("proxy_pool_enabled must be a boolean".into());
        }
        // sing_box_path is an optional local executable path (empty = auto
        // download into the data directory); it must be a string, never a
        // number/boolean that would stringify into a bogus path.
        if key == "sing_box_path" && !value.is_string() {
            return Err("sing_box_path must be a string".into());
        }
        if key == "update_mirrors" {
            crate::self_update::validate_mirrors(value)?;
        }
        // The theme every console of this gateway shows while
        // `shared_theme_enabled` is on. Each part is checked on its own, so a
        // value that reaches the store through MCP or a partial console save
        // can never be one the console has no rendering for.
        if key == "shared_theme_enabled" && !value.is_boolean() {
            return Err("shared_theme_enabled must be a boolean".into());
        }
        let theme_choice = match key {
            "shared_theme_skin" | "shared_theme_log_style" | "shared_theme_nav_layout" => {
                Some(&["sepia", "octopus"][..])
            }
            "shared_theme_mode" => Some(&["dark", "light", "system"][..]),
            "shared_theme_accent" => Some(&["Sage", "Sky", "Lavender", "Sand"][..]),
            _ => None,
        };
        if let Some(choices) = theme_choice {
            return match value.as_str() {
                Some(choice) if choices.contains(&choice) => Ok(()),
                _ => Err(format!("{key} must be one of {}", choices.join(", "))),
            };
        }
        // The five widths the console's navigation picker offers.
        if key == "shared_theme_sidebar_width" {
            return match value.as_u64() {
                Some(width) if [216, 240, 264, 288, 320].contains(&width) => Ok(()),
                _ => {
                    Err("shared_theme_sidebar_width must be one of 216, 240, 264, 288, 320".into())
                }
            };
        }
        Ok(())
    }

    /// The theme shared by every console of this gateway, `None` while
    /// `shared_theme_enabled` is off. A part missing from the store (the flag
    /// saved on its own) takes the console's default.
    pub fn shared_theme_value(
        settings: &std::collections::HashMap<String, Value>,
    ) -> Option<Value> {
        if !matches!(
            settings.get("shared_theme_enabled"),
            Some(Value::Bool(true))
        ) {
            return None;
        }
        fn part<'a>(
            settings: &'a std::collections::HashMap<String, Value>,
            key: &str,
            fallback: &'a str,
        ) -> &'a str {
            settings
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
        }
        Some(serde_json::json!({
            "skin": part(settings, "shared_theme_skin", "sepia"),
            "mode": part(settings, "shared_theme_mode", "dark"),
            "accent": part(settings, "shared_theme_accent", "Sage"),
            "log_style": part(settings, "shared_theme_log_style", "sepia"),
            "nav_layout": part(settings, "shared_theme_nav_layout", "sepia"),
            "sidebar_width": settings
                .get("shared_theme_sidebar_width")
                .and_then(Value::as_u64)
                .unwrap_or(216),
        }))
    }
    pub async fn settings(&self) -> Result<std::collections::HashMap<String, Value>, String> {
        Self::settings_on(&self.pool).await
    }
    pub(crate) async fn settings_on<'c>(
        db: impl sqlx::Executor<'c, Database = sqlx::Any>,
    ) -> Result<std::collections::HashMap<String, Value>, String> {
        let rows = sqlx::query("SELECT key, value FROM workspace_settings")
            .fetch_all(db)
            .await
            .map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.get::<String, _>("key"),
                    serde_json::from_str(&row.get::<String, _>("value"))
                        .map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }
    /// Whether the built-in MCP server accepts requests. Absent setting = on;
    /// per-key grants are still required, so a global off only adds a gate.
    pub async fn mcp_server_enabled(&self) -> Result<bool, String> {
        Ok(self
            .settings()
            .await?
            .get("mcp_server_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }

    /// Whether copying a stored client-key secret requires the administrator's
    /// current TOTP code. Absent setting means enabled to preserve the secure
    /// behavior introduced with copyable client keys.
    pub async fn require_totp_for_key_copy(&self) -> Result<bool, String> {
        Ok(self
            .settings()
            .await?
            .get("require_totp_for_key_copy")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }
    /// How many failed key-login attempts one client address may make inside
    /// the limiter's window (`key_login.rs`). An absent or unusable setting
    /// means the default, so the limit can never fall open.
    pub async fn key_login_max_failed(&self) -> Result<u64, String> {
        Ok(self
            .settings()
            .await?
            .get("key_login_max_failed")
            .and_then(Value::as_u64)
            .filter(|value| *value >= 1)
            .unwrap_or(KEY_LOGIN_MAX_FAILED_DEFAULT))
    }
    /// Window aggregates for the console dashboard. `key_id` scopes every
    /// aggregate to one client key (cancelled requests stay counted, exactly
    /// like the unfiltered totals); `None` aggregates every key.
    pub async fn analytics_for(
        &self,
        period: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        self.analytics_for_sections(period, from, to, key_id, &AnalyticsSections::ALL)
            .await
    }
    /// `analytics_for` computing only the selected sections: the others are
    /// neither queried nor present in the response (`window` always is).
    pub async fn analytics_for_sections(
        &self,
        period: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
        sections: &AnalyticsSections,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        // An unscoped window reads the hourly rollup. A key-scoped one reads
        // its totals, comparison window and series from the rollup's `key_all`
        // rows (every status, the unfiltered totals contract) so they survive
        // a details prune (issue #34); the breakdown sections stay raw — the
        // rollup carries no key×model or key×provider cross dimension, and
        // after a prune they read empty (the console discloses the prune).
        let Some(key_id) = key_id else {
            return self.analytics_from_rollup(&window, sections).await;
        };
        let (time_predicates, time_binds) = window_predicates(&window, "r.created_at");
        let mut predicates = time_predicates;
        let mut binds = time_binds;
        predicates.push("r.client_key_id = ?".to_string());
        binds.push(key_id.to_string());
        let key_group = rollup::GroupFilter {
            dimension: rollup::KEY_ALL,
            id: key_id,
        };
        let mut response = serde_json::Map::new();
        if sections.totals || sections.series {
            let rows = self
                .rollup_window(
                    &[rollup::KEY_ALL],
                    window.from.as_deref(),
                    window.to.as_deref(),
                    rollup::Bucket::of(window.bucket_seconds),
                    Some(key_group),
                )
                .await?;
            if sections.totals {
                let totals = Self::totals_json(Self::fold_rows(&rows, rollup::KEY_ALL));
                response.extend(totals.as_object().cloned().unwrap_or_default());
            }
            if sections.series {
                let mut points: Vec<&rollup::RollupRow> =
                    rows.iter().filter(|row| row.time.is_some()).collect();
                points.sort_by(|a, b| a.time.cmp(&b.time));
                let series = points
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "time": row.time,
                            "requests": row.requests,
                            "successful": row.successful,
                            "cost_micros": row.cost_micros,
                            "tokens": row.input_tokens + row.output_tokens,
                            "latency_ms": row.latency_ms(),
                        })
                    })
                    .collect::<Vec<_>>();
                response.insert("series".to_string(), serde_json::json!(series));
            }
        }
        if sections.previous_totals {
            let previous_totals = match &window.previous {
                Some((previous_from, previous_to)) => {
                    let rows = self
                        .rollup_window(
                            &[rollup::KEY_ALL],
                            Some(previous_from),
                            Some(previous_to),
                            rollup::Bucket::None,
                            Some(key_group),
                        )
                        .await?;
                    Self::totals_json(rows)
                }
                None => serde_json::Value::Null,
            };
            response.insert("previous_totals".to_string(), previous_totals);
        }
        // `latency_ms` averages every TERMINAL request (failed/cancelled
        // included; in-flight rows carry a placeholder 0 that would drag the
        // mean down). Coverage follows the recorded settlement, never today's
        // catalog. PostgreSQL cannot sum booleans and MySQL widens integer
        // sums, so the boolean aggregates are explicit CASE expressions and
        // every integer sum is pinned by `int_sum`; `avg_f64` pins the means
        // for the same sqlx Any decoding reason.
        let kind = self.pool.kind();
        let bucket = bucket_key(kind, "r.created_at", window.bucket_seconds);
        let sum = |expression: &str| int_sum(kind, expression);
        let avg = |expression: &str| avg_f64(kind, expression);
        let success = "CASE WHEN r.status = 'success' THEN 1 ELSE 0 END";
        // Provider success rates read the ATTEMPT status: an attempt that
        // failed on one channel and succeeded on another credits only the
        // channel that actually succeeded.
        let successful_attempt = "CASE WHEN a.status = 'success' THEN 1 ELSE 0 END";
        // Non-Gemini inbound requests store an empty `requests.model`; resolve it to
        // the final successful attempt's upstream model. Only successful requests are
        // counted: cancelled/failed records (often with no upstream attempt at all)
        // used to collapse into one large unnamed bar in the model chart. The
        // non-empty filter is a per-row predicate (the identity precedes grouping)
        // because PostgreSQL does not resolve output aliases inside HAVING.
        let served_model = format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, r.model)");
        let by_model_sql = format!(
            "SELECT {served_model} AS resolved_model, COUNT(*) requests FROM requests r WHERE r.status = 'success'{} AND {served_model} != '' GROUP BY resolved_model ORDER BY requests DESC",
            and_clause(&predicates)
        );
        // Provider health keeps failed attempts (they are the failure signal behind
        // the success-rate column) but skips cancelled requests entirely.
        // `attempts` counts attempt rows; `successful_attempts` counts attempt
        // rows whose own status is `success`; `requests` counts distinct client
        // requests that reached the provider, and `successful_requests` counts
        // those with at least one successful attempt on this channel (a
        // failover request that succeeded elsewhere is not a success here).
        // Deleted providers clear `attempts.provider_id`, so their surviving
        // attempts group under NULL (rendered as "(deleted provider)" on usage
        // surfaces). The request-level budget diagnostic also has a NULL
        // provider but is not a channel attempt; exclude it explicitly while
        // keeping every real attempt whose provider row is gone.
        let real_channel_attempt = format!(
            "(a.provider_id IS NOT NULL OR COALESCE(a.error, '') NOT LIKE '{BUDGET_DIAGNOSTIC_PREFIX}%')"
        );
        let provider_predicates = concat_predicates(
            &[
                real_channel_attempt.as_str(),
                "r.status != 'cancelled'",
                NOT_IN_FLIGHT,
            ],
            &predicates,
        );
        let by_provider_sql = format!(
            "SELECT a.provider_id, COUNT(*) attempts, COUNT(DISTINCT a.request_id) requests, COUNT(DISTINCT CASE WHEN a.status = 'success' THEN a.request_id END) successful_requests, {successful_attempts} successful_attempts, COALESCE({latency_ms}, 0.0) latency_ms FROM attempts a JOIN requests r ON r.id = a.request_id{} GROUP BY a.provider_id",
            where_clause(&provider_predicates),
            successful_attempts = sum(successful_attempt),
            latency_ms = avg("a.latency_ms"),
        );
        // Per-provider trend rows use exactly the `series` bucket keys; empty
        // buckets are omitted (the console zero-fills them client-side).
        // `successful_attempts` counts the successful attempt rows themselves,
        // so each bar carries its own true attempt success rate.
        let by_provider_series_sql = format!(
            "SELECT {bucket} time, a.provider_id, COUNT(*) attempts, {successful_attempts} successful_attempts FROM attempts a JOIN requests r ON r.id = a.request_id{} GROUP BY time, a.provider_id ORDER BY time, a.provider_id",
            where_clause(&provider_predicates),
            successful_attempts = sum(successful_attempt),
        );
        // Route performance must be aggregated over the whole window instead of the
        // newest request page, so routes whose recent traffic fell out of that page
        // still report their real totals. Direct (unrouted) requests are excluded.
        let route_predicates =
            concat_predicates(&["r.route IS NOT NULL", "r.route != ''"], &predicates);
        let by_route_sql = format!(
            "SELECT r.route, COUNT(*) requests, {successful} successful, {tokens} tokens, COALESCE({latency_ms}, 0.0) latency_ms FROM requests r{} GROUP BY r.route ORDER BY requests DESC",
            where_clause(&route_predicates),
            successful = sum(success),
            tokens = sum("r.input_tokens + r.output_tokens"),
            latency_ms = avg(&format!("CASE WHEN {NOT_IN_FLIGHT} THEN r.latency_ms END")),
        );
        if sections.by_model {
            let by_model = bind_strings(sqlx::query(&by_model_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| {
                    serde_json::json!({"model":row.get::<String, _>("resolved_model"),"requests":row.get::<i64, _>("requests")})
                })
                .collect::<Vec<_>>();
            response.insert("by_model".to_string(), serde_json::json!(by_model));
        }
        if sections.by_provider {
            let by_provider = bind_strings(sqlx::query(&by_provider_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| {
                    serde_json::json!({"provider_id":row.get::<Option<i64>, _>("provider_id"),"attempts":row.get::<i64, _>("attempts"),"requests":row.get::<i64, _>("requests"),"successful_requests":row.get::<i64, _>("successful_requests"),"successful_attempts":row.get::<i64, _>("successful_attempts"),"latency_ms":row.get::<f64, _>("latency_ms")})
                })
                .collect::<Vec<_>>();
            response.insert("by_provider".to_string(), serde_json::json!(by_provider));
        }
        if sections.by_provider_series {
            let by_provider_series = bind_strings(sqlx::query(&by_provider_series_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| {
                    serde_json::json!({"time":row.get::<String, _>("time"),"provider_id":row.get::<Option<i64>, _>("provider_id"),"attempts":row.get::<i64, _>("attempts"),"successful_attempts":row.get::<i64, _>("successful_attempts")})
                })
                .collect::<Vec<_>>();
            response.insert(
                "by_provider_series".to_string(),
                serde_json::json!(by_provider_series),
            );
        }
        if sections.by_route {
            let by_route = bind_strings(sqlx::query(&by_route_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| {
                    serde_json::json!({"route":row.get::<String, _>("route"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})
                })
                .collect::<Vec<_>>();
            response.insert("by_route".to_string(), serde_json::json!(by_route));
        }
        if sections.coverage {
            response.insert("coverage".to_string(), self.coverage_json().await?);
        }
        response.insert("window".to_string(), window_json(&window));
        Ok(serde_json::Value::Object(response))
    }

    /// Coverage is gateway-wide (never period- or key-scoped): it answers
    /// "has this gateway ever served traffic" and gives the `all` window a
    /// start for RPM/TPM without a second `period=all` fetch. MIN/MAX walk
    /// the `requests_window` index; a COUNT(*) would scan the whole table.
    /// A details prune freezes the first instant in the rollup meta, so the
    /// start survives the rows; `details_pruned_through` discloses the prune
    /// (issue #34) and the gateway has usage when either source answers.
    async fn coverage_json(&self) -> Result<serde_json::Value, String> {
        let coverage = sqlx::query(
            "SELECT (SELECT MIN(created_at) FROM requests) AS first_request_at, (SELECT MAX(created_at) FROM requests) AS latest_request_at",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let first_request_at = self
            .rollup_meta(rollup::FIRST_REQUEST_AT)
            .await?
            .or_else(|| coverage.get::<Option<String>, _>("first_request_at"));
        Ok(serde_json::json!({
            "has_usage": first_request_at.is_some(),
            "first_request_at": first_request_at,
            "latest_request_at": coverage.get::<Option<String>, _>("latest_request_at"),
            "details_pruned_through": self.rollup_meta(rollup::DETAILS_PRUNED_THROUGH).await?,
        }))
    }
    /// Token/cost usage over one window, grouped by key, route, provider,
    /// model, upstream_model or client (User-Agent). Attribution is per
    /// REQUEST row: tokens and cost are counted once, never summed across
    /// attempts, and the provider is the last successful attempt's provider
    /// (the one that actually served the reply). `model`/`upstream_model`/
    /// `provider` groups count successful requests only — the same convention
    /// the console charts use; `key`/`route`/`client` groups count every
    /// non-cancelled request and report `successful` separately. `key_id`
    /// scopes every measure to one client key.
    pub async fn usage_for(
        &self,
        period: &str,
        group_by: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        // Unscoped reads use the rollup for every dimension it carries; a
        // key-scoped read uses it for the key's own row and totals. The other
        // key-scoped breakdowns stay raw (no cross dimension in the rollup).
        if let Some(dimension) = rollup::dimension(group_by)
            && (key_id.is_none() || group_by == "key")
        {
            let scope = key_id.map(|id| rollup::GroupFilter { dimension, id });
            return self
                .usage_from_rollup(&window, period, group_by, scope)
                .await;
        }
        // Group by identity first and join the display label onto the grouped
        // rows, so the per-request `SERVED_PROVIDER` subquery never runs just
        // to name a group.
        let label_join = match group_by {
            "key" => "LEFT JOIN client_keys k ON k.id = g.group_value",
            "provider" => "LEFT JOIN providers p ON p.id = g.group_value",
            _ => "",
        };
        // For route/model/upstream_model/client the identity IS the display value.
        let label_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')",
            "provider" => "COALESCE(p.name, '(deleted provider)')",
            _ => "g.group_value",
        };
        let (mut predicates, mut binds) = window_predicates(&window, "r.created_at");
        if let Some(key_id) = key_id {
            predicates.push("r.client_key_id = ?".to_string());
            binds.push(key_id.to_string());
        }
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        let avg = |expression: &str| avg_f64(kind, expression);
        // TTFT averages successful requests only (failed/cancelled rows carry
        // no or partial first-byte timing); `last_active` is the newest
        // request timestamp in the window.
        let measures = format!(
            "COUNT(*) requests, {successful} successful, {input_tokens} input_tokens, {output_tokens} output_tokens, {cached_tokens} cached_tokens, {reasoning_tokens} reasoning_tokens, {cost_micros} cost_micros, {avg_first_byte_ms} avg_first_byte_ms, MAX(r.created_at) last_active",
            successful = sum("CASE WHEN r.status = 'success' THEN 1 ELSE 0 END"),
            input_tokens = sum("r.input_tokens"),
            output_tokens = sum("r.output_tokens"),
            cached_tokens = sum("r.cached_tokens"),
            reasoning_tokens = sum("r.reasoning_tokens"),
            cost_micros = sum("r.cost_micros"),
            avg_first_byte_ms = avg("CASE WHEN r.status = 'success' THEN r.first_byte_ms END"),
        );
        // The identity expression is grouped via its own alias; the label is
        // joined onto the grouped rows afterwards, so equal display names never
        // merge two identities.
        let groups_sql = format!(
            "SELECT g.group_value, {label_expr} AS label, g.requests, g.successful, g.input_tokens, g.output_tokens, g.cached_tokens, g.reasoning_tokens, g.cost_micros, g.avg_first_byte_ms, g.last_active FROM (SELECT {group_expr} AS group_value, {measures} FROM requests r WHERE {group_filter}{filters} GROUP BY group_value) g {label_join} ORDER BY g.requests DESC, label"
        );
        // Totals carry no label and never join.
        let totals_sql = format!("SELECT {measures} FROM requests r WHERE {group_filter}{filters}");
        let groups = bind_strings(sqlx::query(&groups_sql), &binds);
        let totals = bind_strings(sqlx::query(&totals_sql), &binds);
        let read = |row: &sqlx::any::AnyRow| {
            serde_json::json!({
                "requests": row.get::<i64, _>("requests"),
                "successful": row.get::<i64, _>("successful"),
                "input_tokens": row.get::<i64, _>("input_tokens"),
                "output_tokens": row.get::<i64, _>("output_tokens"),
                "cached_tokens": row.get::<i64, _>("cached_tokens"),
                "reasoning_tokens": row.get::<i64, _>("reasoning_tokens"),
                "cost_micros": row.get::<i64, _>("cost_micros"),
                "avg_first_byte_ms": row.get::<Option<f64>, _>("avg_first_byte_ms"),
                "last_active": row.get::<Option<String>, _>("last_active"),
            })
        };
        let mut groups = groups
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                let mut entry = read(row);
                entry[label] = serde_json::json!(row.get::<String, _>("label"));
                match group_by {
                    "key" => {
                        entry["client_key_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    "provider" => {
                        entry["provider_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    _ => {}
                }
                entry
            })
            .collect::<Vec<_>>();
        if group_by == "key" {
            // Billing cross-detail: each key row carries its called-model
            // breakdown (the client-requested name, same convention as
            // `group_by=model`), so the receipt needs one request, not two
            // flat lists. Cancelled requests stay excluded, like the row.
            let models_sql = format!(
                "SELECT r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}) AS resolved_model, COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cost_micros} cost_micros FROM requests r WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''{filters} GROUP BY r.client_key_id, resolved_model ORDER BY requests DESC, resolved_model",
                input_tokens = sum("r.input_tokens"),
                output_tokens = sum("r.output_tokens"),
                cost_micros = sum("r.cost_micros"),
            );
            let rows = bind_strings(sqlx::query(&models_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let mut by_key: std::collections::HashMap<Option<i64>, Vec<serde_json::Value>> =
                std::collections::HashMap::new();
            for row in rows {
                by_key
                    .entry(row.get::<Option<i64>, _>("client_key_id"))
                    .or_default()
                    .push(serde_json::json!({
                        "model": row.get::<String, _>("resolved_model"),
                        "requests": row.get::<i64, _>("requests"),
                        "input_tokens": row.get::<i64, _>("input_tokens"),
                        "output_tokens": row.get::<i64, _>("output_tokens"),
                        "cost_micros": row.get::<i64, _>("cost_micros"),
                    }));
            }
            for entry in &mut groups {
                let id = entry["client_key_id"].as_i64();
                entry["models"] = serde_json::json!(by_key.remove(&id).unwrap_or_default());
            }
        }
        let totals = read(
            &totals
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        );
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(&window),
            "totals": totals,
            "groups": groups,
        }))
    }
    /// Dimension time series with exactly the `analytics.series` bucket keys
    /// (hourly for spans ≤ 24 hours, daily otherwise). Empty buckets are
    /// omitted — the console zero-fills them. Grouping reuses the `usage_for`
    /// identity expressions; `label` is display-only, `group_value` carries
    /// the id. `key_id` scopes every row to one client key.
    pub async fn usage_series(
        &self,
        period: &str,
        group_by: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        if let Some(dimension) = rollup::dimension(group_by)
            && (key_id.is_none() || group_by == "key")
        {
            let scope = key_id.map(|id| rollup::GroupFilter { dimension, id });
            return self
                .usage_series_from_rollup(&window, period, group_by, scope)
                .await;
        }
        let label_join = match group_by {
            "key" => "LEFT JOIN client_keys k ON k.id = g.group_value",
            "provider" => "LEFT JOIN providers p ON p.id = g.group_value",
            _ => "",
        };
        let label_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')",
            "provider" => "COALESCE(p.name, '(deleted provider)')",
            _ => "g.group_value",
        };
        let (mut predicates, mut binds) = window_predicates(&window, "r.created_at");
        if let Some(key_id) = key_id {
            predicates.push("r.client_key_id = ?".to_string());
            binds.push(key_id.to_string());
        }
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        let bucket = bucket_key(kind, "r.created_at", window.bucket_seconds);
        let sql = format!(
            "SELECT g.time, g.group_value, {label_expr} AS label, g.requests, g.input_tokens, g.output_tokens, g.cached_tokens, g.reasoning_tokens, g.cost_micros FROM (SELECT {bucket} time, {group_expr} AS group_value, COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cached_tokens} cached_tokens, {reasoning_tokens} reasoning_tokens, {cost_micros} cost_micros FROM requests r WHERE {group_filter}{filters} GROUP BY time, group_value) g {label_join} ORDER BY g.time, g.requests DESC, label",
            input_tokens = sum("r.input_tokens"),
            output_tokens = sum("r.output_tokens"),
            cached_tokens = sum("r.cached_tokens"),
            reasoning_tokens = sum("r.reasoning_tokens"),
            cost_micros = sum("r.cost_micros"),
        );
        let query = bind_strings(sqlx::query(&sql), &binds);
        let series = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                let mut entry = serde_json::json!({
                    "time": row.get::<String, _>("time"),
                    "requests": row.get::<i64, _>("requests"),
                    "input_tokens": row.get::<i64, _>("input_tokens"),
                    "output_tokens": row.get::<i64, _>("output_tokens"),
                    "cached_tokens": row.get::<i64, _>("cached_tokens"),
                    "reasoning_tokens": row.get::<i64, _>("reasoning_tokens"),
                    "cost_micros": row.get::<i64, _>("cost_micros"),
                });
                entry[label] = serde_json::json!(row.get::<String, _>("label"));
                match group_by {
                    "key" => {
                        entry["client_key_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    "provider" => {
                        entry["provider_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    _ => {}
                }
                entry
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(&window),
            "series": series,
        }))
    }
    /// The Overview's year activity grid: daily request/token buckets over the
    /// 53 Monday-first UTC weeks ending this week — the only days the grid can
    /// show — instead of a `period=all` scan of the whole request table. The
    /// bucket keys are exactly the daily keys of `analytics.series`.
    pub async fn activity_calendar(&self, now: DateTime<Utc>) -> Result<Value, String> {
        let today = day_start(now);
        let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
        let from = monday - Duration::days(52 * 7);
        let window = PeriodWindow {
            from: Some(cutoff_floor(from)),
            to: Some(cutoff(now)),
            previous: None,
            bucket_seconds: 86400,
        };
        let rows = self
            .rollup_window(
                &[rollup::TOTAL],
                window.from.as_deref(),
                window.to.as_deref(),
                rollup::Bucket::Day,
                None,
            )
            .await?;
        let mut days: Vec<(String, &crate::rollup::RollupRow)> = rows
            .iter()
            .filter_map(|row| row.time.as_ref().map(|time| (time.clone(), row)))
            .collect();
        days.sort_by(|a, b| a.0.cmp(&b.0));
        let series = days
            .into_iter()
            .map(|(time, row)| {
                serde_json::json!({
                    "time": time,
                    "requests": row.requests,
                    "tokens": row.input_tokens + row.output_tokens,
                })
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({ "window": window_json(&window), "series": series }))
    }
    /// Live routing lane: per key/model aggregates over the last `window`
    /// seconds, read straight from the request rows (the quota minute buckets
    /// cannot split by model). `tps` is output tokens per second over the
    /// window; `cache_rate` is cached/input clamped to 1. Cancelled requests
    /// are excluded, matching the other usage surfaces.
    pub async fn usage_live(&self, window_seconds: i64) -> Result<serde_json::Value, String> {
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        // Rust-computed `[cutoff, now)` lower bound: identical to the old
        // `strftime(…, 'now', '-N seconds')` floor-to-second cutoff, without
        // the SQLite-only modifier syntax.
        let cutoff = cutoff_floor(Utc::now() - Duration::seconds(window_seconds));
        let sql = format!(
            "SELECT r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') AS served_model, COUNT(*) requests, {tokens} tokens, {output_tokens} output_tokens, {input_tokens} input_tokens, {cached_tokens} cached_tokens FROM requests r WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND r.created_at >= ? GROUP BY r.client_key_id, served_model ORDER BY requests DESC",
            tokens = sum("r.input_tokens + r.output_tokens"),
            output_tokens = sum("r.output_tokens"),
            input_tokens = sum("r.input_tokens"),
            cached_tokens = sum("r.cached_tokens"),
        );
        let rows = sqlx::query(&sql)
            .bind(&cutoff)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let groups = rows
            .iter()
            .map(|row| {
                let output = row.get::<i64, _>("output_tokens");
                let input = row.get::<i64, _>("input_tokens");
                let cached = row.get::<i64, _>("cached_tokens");
                serde_json::json!({
                    "key_id": row.get::<Option<i64>, _>("client_key_id"),
                    "model": row.get::<String, _>("served_model"),
                    "requests": row.get::<i64, _>("requests"),
                    "tokens": row.get::<i64, _>("tokens"),
                    "input_tokens": input,
                    "cached_tokens": cached,
                    "tps": output as f64 / window_seconds as f64,
                    "cache_rate": if input > 0 { (cached as f64 / input as f64).min(1.0) } else { 0.0 },
                })
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({
            "window_seconds": window_seconds,
            "groups": groups,
        }))
    }
    /// Per-request routing records for the live routing graph: every request
    /// whose END time (`created_at + latency_ms`) falls inside the last
    /// `window_seconds`, each with its full ordered attempt chain (provider,
    /// upstream key, per-hop outcome). The lower bound is the same UTC cutoff
    /// `usage_live` uses; the end-time comparison is dialect-specific (SQLite
    /// `strftime`, PostgreSQL/MySQL epoch milliseconds). Cancelled requests
    /// stay excluded like `usage_live`.
    pub async fn usage_routing(&self, window_seconds: i64) -> Result<serde_json::Value, String> {
        let kind = self.pool.kind();
        let cutoff_at = Utc::now() - Duration::seconds(window_seconds);
        let cutoff = cutoff_floor(cutoff_at);
        // The window test is on the request's END time (`created_at +
        // latency_ms`). SQLite keeps its native expression; PostgreSQL/MySQL
        // compare epoch milliseconds (the same instant, no TEXT arithmetic).
        let ends_inside_window = match kind {
            DatabaseKind::Sqlite => format!(
                "strftime('{CUTOFF_FORMAT}', r.created_at, '+' || (r.latency_ms / 1000.0) || ' seconds') >= ?"
            ),
            DatabaseKind::Postgres => {
                "EXTRACT(EPOCH FROM r.created_at::timestamptz) * 1000 + r.latency_ms >= ?".to_string()
            }
            DatabaseKind::MySql => "TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', STR_TO_DATE(SUBSTR(r.created_at, 1, 19), '%Y-%m-%dT%H:%i:%s')) * 1000 + r.latency_ms >= ?".to_string(),
        };
        // A request that ended inside the window started at most a day
        // earlier, so the end-time test only scans the last day instead of
        // the whole request table.
        let sql = format!(
            "SELECT r.id, r.created_at, r.latency_ms, r.client_key_id, COALESCE(k.name, '(deleted key)') key_name, r.route, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') model, r.status, r.user_agent FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND r.created_at >= ? AND {ends_inside_window} ORDER BY r.created_at DESC"
        );
        let query = sqlx::query(&sql);
        let query = if kind == DatabaseKind::Sqlite {
            query
                .bind(cutoff_floor(cutoff_at - Duration::hours(24)))
                .bind(cutoff)
        } else {
            query
                .bind(cutoff_floor(cutoff_at - Duration::hours(24)))
                .bind(cutoff_at.timestamp_millis())
        };
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        // One attempts scan per 500-request chunk instead of one query per
        // request; the whole chain of a request is always inside one chunk, so
        // `ORDER BY id` keeps each request's attempts in the same order the
        // per-request query produced.
        const REQUEST_CHUNK: usize = 500;
        let mut attempts_by_request: std::collections::HashMap<String, Vec<serde_json::Value>> =
            std::collections::HashMap::new();
        let request_ids: Vec<String> = rows.iter().map(|row| row.get::<String, _>("id")).collect();
        for chunk in request_ids.chunks(REQUEST_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT request_id, provider_id, provider_key_id, status, error, latency_ms FROM attempts WHERE request_id IN ({placeholders}) ORDER BY id"
            );
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.as_str());
            }
            let attempts = query
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            for attempt in &attempts {
                let request_id: String = attempt.get::<String, _>("request_id");
                attempts_by_request
                    .entry(request_id)
                    .or_default()
                    .push(serde_json::json!({
                        "provider_id": attempt.get::<Option<i64>, _>("provider_id"),
                        "provider_key_id": attempt.get::<Option<i64>, _>("provider_key_id"),
                        "status": attempt.get::<String, _>("status"),
                        "error": attempt.get::<Option<String>, _>("error"),
                        "latency_ms": attempt.get::<i64, _>("latency_ms"),
                    }));
            }
        }
        let mut records = Vec::new();
        for row in &rows {
            let id: String = row.get("id");
            records.push(serde_json::json!({
                "request_id": id,
                "created_at": row.get::<String, _>("created_at"),
                "latency_ms": row.get::<i64, _>("latency_ms"),
                "client_key_id": row.get::<Option<i64>, _>("client_key_id"),
                "key_name": row.get::<String, _>("key_name"),
                "route": row.get::<Option<String>, _>("route"),
                "model": row.get::<String, _>("model"),
                "status": row.get::<String, _>("status"),
                "user_agent": row.get::<Option<String>, _>("user_agent"),
                "attempts": attempts_by_request.remove(&id).unwrap_or_default(),
            }));
        }
        Ok(serde_json::json!({
            "window_seconds": window_seconds,
            "records": records,
        }))
    }
    /// Per-key period usage plus the quota counters the limits are actually
    /// checked against: `token_limit` uses the all-time `quota_usage` token
    /// sum, `max_amount_micros` today's UTC day bucket, `rpm`/`tpm` the
    /// current UTC minute bucket. Keys without any rows report zeros.
    pub async fn client_key_usage(
        &self,
        period: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let window = period_window(period, from, to)?;
        let (predicates, binds) = window_predicates(&window, "created_at");
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        // Quota periods are written from chrono (`%Y%m%d`, `%Y%m%d%H%M`), so
        // the read side computes the same UTC keys instead of `strftime(…,
        // 'now')`; one clock read keeps every row on one instant.
        let now = Utc::now();
        let day = now.format("%Y%m%d").to_string();
        let minute_period = now.format("%Y%m%d%H%M").to_string();
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM client_keys WHERE deleting_at IS NULL ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        // One grouped scan of the window for every key: a per-key query each
        // scanned the window once more and took a minute per key on a large
        // gateway.
        let usage_sql = format!(
            "SELECT client_key_id, COUNT(*) requests, {successful} successful, {tokens} tokens, {cost_micros} cost_micros FROM requests WHERE status NOT IN ('pending', 'routing'){filters} GROUP BY client_key_id",
            successful = sum("CASE WHEN status = 'success' THEN 1 ELSE 0 END"),
            tokens = sum("input_tokens + output_tokens"),
            cost_micros = sum("cost_micros"),
        );
        let usage = bind_strings(sqlx::query(&usage_sql), &binds)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let usage: std::collections::HashMap<i64, &sqlx::any::AnyRow> = usage
            .iter()
            .filter_map(|row| {
                row.get::<Option<i64>, _>("client_key_id")
                    .map(|id| (id, row))
            })
            .collect();
        // One grouped quota scan for every key instead of three statements per
        // key: all-time tokens, today's spend and the current-minute counters
        // in a single row per key. The minute bucket is unique per key, so the
        // conditional sum is that row's value; absent keys report zeros.
        let quota_sql = format!(
            "SELECT client_key_id, {all_tokens} token_limit_used, {day_amount} amount_used_today_micros, {minute_requests} rpm_used, {minute_tokens} tpm_used FROM quota_usage GROUP BY client_key_id",
            all_tokens = int_sum(kind, "tokens"),
            day_amount = int_sum(kind, "CASE WHEN period = ? THEN amount_micros ELSE 0 END"),
            minute_requests = int_sum(kind, "CASE WHEN period = ? THEN requests ELSE 0 END"),
            minute_tokens = int_sum(kind, "CASE WHEN period = ? THEN tokens ELSE 0 END"),
        );
        let quota = sqlx::query(&quota_sql)
            .bind(&day)
            .bind(&minute_period)
            .bind(&minute_period)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let quota: std::collections::HashMap<i64, (i64, i64, i64, i64)> = quota
            .iter()
            .map(|row| {
                (
                    row.get::<i64, _>("client_key_id"),
                    (
                        row.get::<i64, _>("token_limit_used"),
                        row.get::<i64, _>("amount_used_today_micros"),
                        row.get::<i64, _>("rpm_used"),
                        row.get::<i64, _>("tpm_used"),
                    ),
                )
            })
            .collect();
        let mut keys = Vec::new();
        for id in ids {
            // A key without a row in the window reports zeros.
            let row = usage.get(&id).copied();
            let (token_limit_used, amount_used_today_micros, rpm_used, tpm_used) =
                quota.get(&id).copied().unwrap_or((0, 0, 0, 0));
            keys.push(serde_json::json!({
                "key_id": id,
                "requests": row.map(|row| row.get::<i64, _>("requests")).unwrap_or(0),
                "successful": row.map(|row| row.get::<i64, _>("successful")).unwrap_or(0),
                "tokens": row.map(|row| row.get::<i64, _>("tokens")).unwrap_or(0),
                "cost_micros": row.map(|row| row.get::<i64, _>("cost_micros")).unwrap_or(0),
                "token_limit_used": token_limit_used,
                "amount_used_today_micros": amount_used_today_micros,
                "rpm_used": rpm_used,
                "tpm_used": tpm_used,
            }));
        }
        Ok(keys)
    }

    /// The quota counters a client key's limits are checked against: all-time
    /// tokens (`token_limit`), today's UTC spend (`max_amount_micros`) and the
    /// current UTC minute's requests and tokens (`rpm`, `tpm`). `day` and
    /// `minute_period` are the quota bucket keys of one clock reading. This is
    /// the single-key path (key-login panel); `client_key_usage` reads every
    /// key's counters in one grouped `quota_usage` query.
    async fn key_quota_counters(
        &self,
        id: i64,
        day: &str,
        minute_period: &str,
    ) -> Result<(i64, i64, i64, i64), String> {
        let kind = self.pool.kind();
        let token_limit_sql = format!(
            "SELECT {} FROM quota_usage WHERE client_key_id = ?",
            int_sum(kind, "tokens")
        );
        let amount_sql = format!(
            "SELECT {} FROM quota_usage WHERE client_key_id = ? AND period = ?",
            int_sum(kind, "amount_micros")
        );
        let token_limit_used: i64 = sqlx::query_scalar(&token_limit_sql)
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let amount_used_today_micros: i64 = sqlx::query_scalar(&amount_sql)
            .bind(id)
            .bind(day)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let minute = sqlx::query(
            "SELECT COALESCE(requests, 0) requests, COALESCE(tokens, 0) tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(id)
        .bind(minute_period)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok((
            token_limit_used,
            amount_used_today_micros,
            minute
                .as_ref()
                .map(|row| row.get::<i64, _>("requests"))
                .unwrap_or(0),
            minute
                .as_ref()
                .map(|row| row.get::<i64, _>("tokens"))
                .unwrap_or(0),
        ))
    }

    /// The quota counters of one client key under the names the key-login
    /// panel reads (`key_login.rs`).
    pub async fn key_panel_quota(&self, id: i64) -> Result<serde_json::Value, String> {
        let now = Utc::now();
        let day = now.format("%Y%m%d").to_string();
        let minute_period = now.format("%Y%m%d%H%M").to_string();
        let (token_limit_used, amount_used_today_micros, rpm_used, tpm_used) =
            self.key_quota_counters(id, &day, &minute_period).await?;
        Ok(serde_json::json!({
            "token_limit_used": token_limit_used,
            "amount_used_today_micros": amount_used_today_micros,
            "rpm_used": rpm_used,
            "tpm_used": tpm_used,
        }))
    }

    /// One client key's all-time request measures for the key-login panel:
    /// the hourly rollup's rows of that key (hours outside the rollup's
    /// coverage are read raw there, both reads scoped to the key's own rows),
    /// so the panel never scans the request table. A key without traffic
    /// answers zeros.
    pub async fn key_panel_usage(&self, key_id: i64) -> Result<serde_json::Value, String> {
        let dimension = rollup::dimension("key").expect("key is a rollup dimension");
        let rows = self
            .rollup_window(
                &[dimension],
                None,
                None,
                rollup::Bucket::None,
                Some(rollup::GroupFilter {
                    dimension,
                    id: key_id,
                }),
            )
            .await?;
        let mut total = rollup::RollupRow::default();
        for row in &rows {
            total.add(row);
        }
        // The figures cover the retained request history: with a retention
        // window the panel says so instead of reading as "since creation".
        let retention_days = self
            .settings()
            .await?
            .get("body_retention_days")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        Ok(serde_json::json!({
            "requests": total.requests,
            "successful": total.successful,
            "input_tokens": total.input_tokens,
            "output_tokens": total.output_tokens,
            "cost_micros": total.cost_micros,
            "avg_first_byte_ms": total.avg_first_byte_ms(),
            "last_active": total.last_active,
            "retention_days": retention_days,
        }))
    }

    /// The key's own recent requests for the key-login panel, newest first
    /// (all statuses, in-flight rows included). `model` is the requested
    /// model, falling back to the serving attempt's model when the request
    /// never decoded one; a row with neither answers an empty name. `limit`
    /// is clamped by the handler.
    pub async fn key_recent_requests(
        &self,
        key_id: i64,
        limit: i64,
    ) -> Result<Vec<KeyRecentRequest>, String> {
        let mut query = sqlx::QueryBuilder::<sqlx::Any>::new(
            "SELECT r.id, r.created_at, COALESCE(NULLIF(r.model, ''), ",
        );
        query
            .push(SERVED_MODEL)
            .push(
                ") model, r.status, r.latency_ms, r.input_tokens, r.output_tokens, r.cost_micros \
                 FROM requests r WHERE r.client_key_id = ",
            )
            .push_bind(key_id)
            .push(" ORDER BY r.created_at DESC, r.id DESC LIMIT ")
            .push_bind(limit);
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| KeyRecentRequest {
                id: row.get("id"),
                created_at: row.get("created_at"),
                model: row.get::<Option<String>, _>("model").unwrap_or_default(),
                status: row.get("status"),
                latency_ms: row.get("latency_ms"),
                input_tokens: row.get("input_tokens"),
                output_tokens: row.get("output_tokens"),
                cost_micros: row.get("cost_micros"),
            })
            .collect())
    }

    /// The hourly rollup's rows of one dimension over a window, summed over
    /// its buckets and ordered by group — the order a SQL `GROUP BY` yields.
    fn fold_rows(rows: &[rollup::RollupRow], dimension: &'static str) -> Vec<rollup::RollupRow> {
        let mut folded: Vec<rollup::RollupRow> = Vec::new();
        for row in rows.iter().filter(|row| row.dimension == dimension) {
            match folded.iter_mut().find(|held| held.group == row.group) {
                Some(held) => held.add(row),
                None => {
                    let mut held = row.clone();
                    held.time = None;
                    folded.push(held)
                }
            }
        }
        folded
    }

    fn totals_json(rows: Vec<rollup::RollupRow>) -> serde_json::Value {
        let mut total = rollup::RollupRow::default();
        for row in rows {
            total.add(&row);
        }
        serde_json::json!({
            "requests": total.requests,
            "input_tokens": total.input_tokens,
            "output_tokens": total.output_tokens,
            "cost_micros": total.cost_micros,
            "successful": total.successful,
            "failed": total.failed,
            "cancelled": total.cancelled,
            "in_flight": total.in_flight,
            "latency_ms": total.latency_ms(),
            "successful_latency_ms": total.successful_latency_ms(),
            "priced_requests": total.priced,
            "unpriced_requests": total.unpriced,
        })
    }

    /// `analytics_for_sections` over the hourly rollup (`rollup.rs`). Every
    /// section is the sum of the rollup's exact addends, so the response is
    /// the one the raw aggregate returns.
    async fn analytics_from_rollup(
        &self,
        window: &PeriodWindow,
        sections: &AnalyticsSections,
    ) -> Result<serde_json::Value, String> {
        let mut dimensions: Vec<&'static str> = Vec::new();
        if sections.totals || sections.series {
            dimensions.push(rollup::TOTAL);
        }
        if sections.by_model {
            dimensions.push(rollup::MODEL);
        }
        if sections.by_provider || sections.by_provider_series {
            dimensions.push(rollup::PROVIDER);
        }
        if sections.by_route {
            dimensions.push(rollup::ROUTE);
        }
        let bucket = if sections.series || sections.by_provider_series {
            rollup::Bucket::of(window.bucket_seconds)
        } else {
            rollup::Bucket::None
        };
        let rows = if dimensions.is_empty() {
            Vec::new()
        } else {
            self.rollup_window(
                &dimensions,
                window.from.as_deref(),
                window.to.as_deref(),
                bucket,
                None,
            )
            .await?
        };
        let mut response = serde_json::Map::new();
        if sections.totals {
            let totals = Self::totals_json(Self::fold_rows(&rows, rollup::TOTAL));
            response.extend(totals.as_object().cloned().unwrap_or_default());
        }
        if sections.previous_totals {
            let previous = match &window.previous {
                Some((from, to)) => {
                    let rows = self
                        .rollup_window(
                            &[rollup::TOTAL],
                            Some(from),
                            Some(to),
                            rollup::Bucket::None,
                            None,
                        )
                        .await?;
                    Self::totals_json(rows)
                }
                None => serde_json::Value::Null,
            };
            response.insert("previous_totals".to_string(), previous);
        }
        if sections.series {
            let mut points: Vec<&rollup::RollupRow> = rows
                .iter()
                .filter(|row| row.dimension == rollup::TOTAL && row.time.is_some())
                .collect();
            points.sort_by(|a, b| a.time.cmp(&b.time));
            let series = points
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "time": row.time,
                        "requests": row.requests,
                        "successful": row.successful,
                        "cost_micros": row.cost_micros,
                        "tokens": row.input_tokens + row.output_tokens,
                        "latency_ms": row.latency_ms(),
                    })
                })
                .collect::<Vec<_>>();
            response.insert("series".to_string(), serde_json::json!(series));
        }
        if sections.by_model {
            let mut models = Self::fold_rows(&rows, rollup::MODEL);
            models.sort_by_key(|row| std::cmp::Reverse(row.requests));
            let by_model = models
                .iter()
                .map(|row| serde_json::json!({"model": row.group, "requests": row.requests}))
                .collect::<Vec<_>>();
            response.insert("by_model".to_string(), serde_json::json!(by_model));
        }
        if sections.by_provider {
            let by_provider = Self::fold_rows(&rows, rollup::PROVIDER)
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "provider_id": row.group.parse::<i64>().ok(),
                        "attempts": row.attempts,
                        "requests": row.attempt_requests,
                        "successful_requests": row.attempt_success_requests,
                        "successful_attempts": row.successful_attempts,
                        "latency_ms": if row.attempts > 0 {
                            row.attempt_latency_sum as f64 / row.attempts as f64
                        } else {
                            0.0
                        },
                    })
                })
                .collect::<Vec<_>>();
            response.insert("by_provider".to_string(), serde_json::json!(by_provider));
        }
        if sections.by_provider_series {
            let mut points: Vec<&rollup::RollupRow> = rows
                .iter()
                .filter(|row| row.dimension == rollup::PROVIDER && row.time.is_some())
                .collect();
            points.sort_by(|a, b| a.time.cmp(&b.time).then_with(|| a.group.cmp(&b.group)));
            let by_provider_series = points
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "time": row.time,
                        "provider_id": row.group.parse::<i64>().ok(),
                        "attempts": row.attempts,
                        "successful_attempts": row.successful_attempts,
                    })
                })
                .collect::<Vec<_>>();
            response.insert(
                "by_provider_series".to_string(),
                serde_json::json!(by_provider_series),
            );
        }
        if sections.by_route {
            let mut routes = Self::fold_rows(&rows, rollup::ROUTE);
            routes.sort_by_key(|row| std::cmp::Reverse(row.requests));
            let by_route = routes
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "route": row.group,
                        "requests": row.requests,
                        "successful": row.successful,
                        "tokens": row.input_tokens + row.output_tokens,
                        "latency_ms": row.latency_ms(),
                    })
                })
                .collect::<Vec<_>>();
            response.insert("by_route".to_string(), serde_json::json!(by_route));
        }
        if sections.coverage {
            response.insert("coverage".to_string(), self.coverage_json().await?);
        }
        response.insert("window".to_string(), window_json(window));
        Ok(serde_json::Value::Object(response))
    }

    /// Display names of the ids a dimension groups by.
    async fn group_labels(&self, table: &str) -> std::collections::HashMap<i64, String> {
        let rows = sqlx::query(&format!("SELECT id, name FROM {table}"))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())
            .unwrap_or_default();
        rows.iter()
            .filter_map(|row| {
                row.get::<Option<i64>, _>("id")
                    .map(|id| (id, row.get::<String, _>("name")))
            })
            .collect()
    }

    /// `usage_for` over the hourly rollup (`rollup.rs`) for the dimensions it
    /// carries. `scope` narrows the read to one key's own rows (the key-scoped
    /// `group_by=key` read); the nested per-key model breakdown stays raw.
    async fn usage_from_rollup(
        &self,
        window: &PeriodWindow,
        period: &str,
        group_by: &str,
        scope: Option<rollup::GroupFilter>,
    ) -> Result<serde_json::Value, String> {
        let dimension = rollup::dimension(group_by).expect("checked by the caller");
        let rows = self
            .rollup_window(
                &[dimension],
                window.from.as_deref(),
                window.to.as_deref(),
                rollup::Bucket::None,
                scope,
            )
            .await?;
        let (label, deleted, labels) = match group_by {
            "key" => (
                "key",
                "(deleted key)",
                self.group_labels("client_keys").await,
            ),
            "provider" => (
                "provider",
                "(deleted provider)",
                self.group_labels("providers").await,
            ),
            _ => (group_by, "", std::collections::HashMap::new()),
        };
        let mut groups: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let id: Option<i64> = row.group.parse().ok();
                let mut entry = serde_json::json!({
                    "requests": row.requests,
                    "successful": row.successful,
                    "input_tokens": row.input_tokens,
                    "output_tokens": row.output_tokens,
                    "cached_tokens": row.cached_tokens,
                    "reasoning_tokens": row.reasoning_tokens,
                    "cost_micros": row.cost_micros,
                    "avg_first_byte_ms": row.avg_first_byte_ms(),
                    "last_active": row.last_active,
                });
                match group_by {
                    "key" | "provider" => {
                        entry[label] = serde_json::json!(
                            id.and_then(|id| labels.get(&id).map(String::as_str))
                                .unwrap_or(deleted)
                        )
                    }
                    _ => entry[label] = serde_json::json!(row.group),
                }
                match group_by {
                    "key" => entry["client_key_id"] = serde_json::json!(id),
                    "provider" => entry["provider_id"] = serde_json::json!(id),
                    _ => {}
                }
                entry
            })
            .collect();
        if group_by == "key" {
            // Billing cross-detail: each key row carries its called-model
            // breakdown (the client-requested name, same convention as
            // `group_by=model`), so the receipt needs one request, not two
            // flat lists. Cancelled requests stay excluded, like the row.
            // Rows that store their requested model (every row since
            // `set_request_model`) group by it directly from the covering
            // index; only legacy rows with an empty model resolve the serving
            // attempt, so that per-row lookup never runs over a whole window.
            let kind = self.pool.kind();
            let (mut predicates, mut binds) = window_predicates(window, "r.created_at");
            predicates.insert(0, "r.status != 'cancelled'".to_string());
            predicates.insert(1, NOT_IN_FLIGHT.to_string());
            if let Some(scope) = scope {
                predicates.push("r.client_key_id = ?".to_string());
                binds.push(scope.id.to_string());
            }
            let measures = format!(
                "COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cost_micros} cost_micros",
                input_tokens = int_sum(kind, "r.input_tokens"),
                output_tokens = int_sum(kind, "r.output_tokens"),
                cost_micros = int_sum(kind, "r.cost_micros"),
            );
            let stored_models = format!(
                "SELECT r.client_key_id, r.model AS resolved_model, {measures} FROM requests r WHERE {} AND r.model != '' GROUP BY r.client_key_id, r.model",
                predicates.join(" AND ")
            );
            predicates.insert(2, "r.model = ''".to_string());
            predicates.push(format!("COALESCE({SERVED_MODEL}, '') != ''"));
            let legacy_models = format!(
                "SELECT r.client_key_id, COALESCE({SERVED_MODEL}, '') AS resolved_model, {measures} FROM requests r WHERE {} GROUP BY r.client_key_id, resolved_model",
                predicates.join(" AND ")
            );
            let mut nested = bind_strings(sqlx::query(&stored_models), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            nested.extend(
                bind_strings(sqlx::query(&legacy_models), &binds)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| e.to_string())?,
            );
            let mut by_key: std::collections::HashMap<Option<i64>, Vec<serde_json::Value>> =
                std::collections::HashMap::new();
            for row in &nested {
                by_key
                    .entry(row.get::<Option<i64>, _>("client_key_id"))
                    .or_default()
                    .push(serde_json::json!({
                        "model": row.get::<String, _>("resolved_model"),
                        "requests": row.get::<i64, _>("requests"),
                        "input_tokens": row.get::<i64, _>("input_tokens"),
                        "output_tokens": row.get::<i64, _>("output_tokens"),
                        "cost_micros": row.get::<i64, _>("cost_micros"),
                    }));
            }
            // `ORDER BY requests DESC, resolved_model`, as the raw aggregate lists them.
            for models in by_key.values_mut() {
                models.sort_by(|a, b| {
                    b["requests"]
                        .as_i64()
                        .cmp(&a["requests"].as_i64())
                        .then_with(|| a["model"].as_str().cmp(&b["model"].as_str()))
                });
            }
            for entry in &mut groups {
                let id = entry["client_key_id"].as_i64();
                entry["models"] = serde_json::json!(by_key.remove(&id).unwrap_or_default());
            }
        }
        groups.sort_by(|a, b| {
            b["requests"]
                .as_i64()
                .cmp(&a["requests"].as_i64())
                .then_with(|| {
                    a[label]
                        .as_str()
                        .unwrap_or_default()
                        .cmp(b[label].as_str().unwrap_or_default())
                })
        });
        let mut total = rollup::RollupRow::default();
        for row in &rows {
            total.add(row);
        }
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(window),
            "totals": {
                "requests": total.requests,
                "successful": total.successful,
                "input_tokens": total.input_tokens,
                "output_tokens": total.output_tokens,
                "cached_tokens": total.cached_tokens,
                "reasoning_tokens": total.reasoning_tokens,
                "cost_micros": total.cost_micros,
                "avg_first_byte_ms": total.avg_first_byte_ms(),
                "last_active": total.last_active,
            },
            "groups": groups,
        }))
    }

    /// `usage_series` over the hourly rollup (`rollup.rs`); same dispatch and
    /// key scope as `usage_from_rollup`.
    async fn usage_series_from_rollup(
        &self,
        window: &PeriodWindow,
        period: &str,
        group_by: &str,
        scope: Option<rollup::GroupFilter>,
    ) -> Result<serde_json::Value, String> {
        let dimension = rollup::dimension(group_by).expect("checked by the caller");
        let rows = self
            .rollup_window(
                &[dimension],
                window.from.as_deref(),
                window.to.as_deref(),
                rollup::Bucket::of(window.bucket_seconds),
                scope,
            )
            .await?;
        let (label, deleted, labels) = match group_by {
            "key" => (
                "key",
                "(deleted key)",
                self.group_labels("client_keys").await,
            ),
            "provider" => (
                "provider",
                "(deleted provider)",
                self.group_labels("providers").await,
            ),
            _ => (group_by, "", std::collections::HashMap::new()),
        };
        let mut series: Vec<serde_json::Value> = rows
            .iter()
            .filter_map(|row| {
                let time = row.time.clone()?;
                let id: Option<i64> = row.group.parse().ok();
                let mut entry = serde_json::json!({
                    "time": time,
                    "requests": row.requests,
                    "input_tokens": row.input_tokens,
                    "output_tokens": row.output_tokens,
                    "cached_tokens": row.cached_tokens,
                    "reasoning_tokens": row.reasoning_tokens,
                    "cost_micros": row.cost_micros,
                });
                match group_by {
                    "key" | "provider" => {
                        entry[label] = serde_json::json!(
                            id.and_then(|id| labels.get(&id).map(String::as_str))
                                .unwrap_or(deleted)
                        )
                    }
                    _ => entry[label] = serde_json::json!(row.group),
                }
                match group_by {
                    "key" => entry["client_key_id"] = serde_json::json!(id),
                    "provider" => entry["provider_id"] = serde_json::json!(id),
                    _ => {}
                }
                Some(entry)
            })
            .collect();
        series.sort_by(|a, b| {
            a["time"]
                .as_str()
                .unwrap_or_default()
                .cmp(b["time"].as_str().unwrap_or_default())
                .then_with(|| b["requests"].as_i64().cmp(&a["requests"].as_i64()))
                .then_with(|| {
                    a[label]
                        .as_str()
                        .unwrap_or_default()
                        .cmp(b[label].as_str().unwrap_or_default())
                })
        });
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(window),
            "series": series,
        }))
    }
}

#[cfg(test)]
mod network_limit_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn network_limit_validation_and_snapshot_fallback_agree() {
        for &limit in NETWORK_LIMITS {
            let name = limit.name;
            assert_eq!(limit.read(&HashMap::new()), limit.default);
            for n in [limit.min, limit.default, limit.max] {
                let value = json!(n);
                Store::validate_setting(name, &value).unwrap();
                assert_eq!(limit.read(&HashMap::from([(name.into(), value)])), n);
            }
            for value in [
                json!(0),
                json!(-1),
                json!(limit.min - 1),
                json!(limit.max + 1),
                json!(1.5),
                json!("30"),
                Value::Null,
            ] {
                assert!(Store::validate_setting(name, &value).is_err());
                assert_eq!(
                    limit.read(&HashMap::from([(name.into(), value)])),
                    limit.default
                );
            }
        }
    }
}
