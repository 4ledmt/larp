//! The performance and memory start options: the profile, the three CPU
//! switches, the historical pipeline preload's limit and the streamed
//! memory budget. Each is resolved once per launch, before anything reads
//! it (the GPU's switches are read once, at their first use), from the
//! first of these that gives it:
//!
//! 1. the command line (`--perf-profile`, `--stream-budget`);
//! 2. its `LARP_*` variable, `0` included;
//! 3. its row in the settings menu (F10, kept in `menu_style.ini`);
//! 4. its key in `options.ini` (the file `LARP_OPTIONS_INI` names);
//! 5. the profile chosen (resolved the same way), for the switches and the
//!    limit;
//! 6. the binary's default: every switch off, no limit, the title's budget.
//!
//! No profile and no default touches the picture: resolution, texture
//! detail and mips are the title's and the menu's own. Only an explicit
//! `auto` or number of MB lowers the streamed memory budget.

use std::collections::BTreeMap;

/// Where a value came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Cli,
    Env,
    Menu,
    Ini,
    Profile,
    Default,
}

impl Origin {
    fn name(self) -> &'static str {
        match self {
            Origin::Cli => "command line",
            Origin::Env => "env",
            Origin::Menu => "F10",
            Origin::Ini => "options.ini",
            Origin::Profile => "profile",
            Origin::Default => "default",
        }
    }
}

/// A set of values for the switches and the limit, chosen by name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// The binary's defaults.
    Stock,
    /// The three CPU switches on; the preload under both guards.
    Optimized,
    /// For 6 to 8 GB cards, 16 GB of RAM and 6 cores: no emitter thread,
    /// the two caches on, at most 1000 preloaded pipelines.
    LowResources,
}

impl Profile {
    pub fn parse(v: &str) -> Option<Profile> {
        match v.trim().to_ascii_lowercase().as_str() {
            "stock" => Some(Profile::Stock),
            "optimizado" | "optimized" | "optimised" => Some(Profile::Optimized),
            "bajos-recursos" | "bajos_recursos" | "low-resources" | "low_resources" | "low" => {
                Some(Profile::LowResources)
            }
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Profile::Stock => "stock",
            Profile::Optimized => "optimizado",
            Profile::LowResources => "bajos-recursos",
        }
    }

    /// The profile's raw value for `key`, if it sets one.
    fn value(self, key: &str) -> Option<&'static str> {
        let (submit, span, bind, limit) = match self {
            Profile::Stock => ("0", "0", "0", "unlimited"),
            Profile::Optimized => ("1", "1", "1", "unlimited"),
            Profile::LowResources => ("0", "1", "1", "1000"),
        };
        match key {
            SUBMIT_SPLIT => Some(submit),
            HEAP_SPAN_CACHE => Some(span),
            FAST_BIND => Some(bind),
            DRAWN_PIPELINE_LIMIT => Some(limit),
            _ => None,
        }
    }
}

/// The historical pipeline preload's limit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Limit {
    Unlimited,
    Count(u64),
}

/// The streamed memory budget.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    /// The title's own: nothing lowered.
    Title,
    /// A third of a card under 10 GiB (`larp_gpu::pager`).
    Auto,
    /// This many MB.
    Mib(u64),
}

impl Stream {
    /// `title`, `auto` or a number of MB (1 to 1048576).
    pub fn parse(v: &str) -> Option<Stream> {
        let v = v.trim();
        if v.eq_ignore_ascii_case("title") {
            return Some(Stream::Title);
        }
        if v.eq_ignore_ascii_case("auto") {
            return Some(Stream::Auto);
        }
        crate::parse_budget_mb(v).ok().map(Stream::Mib)
    }

    pub fn budget(self) -> larp_hle::pager::StreamBudget {
        match self {
            Stream::Title => larp_hle::pager::StreamBudget::Title,
            Stream::Auto => larp_hle::pager::StreamBudget::Auto,
            Stream::Mib(mb) => larp_hle::pager::StreamBudget::Bytes(mb << 20),
        }
    }

    fn shown(self) -> String {
        match self {
            Stream::Title => "title (the game's own, no cut)".to_owned(),
            Stream::Auto => "auto (a third of a card under 10 GiB)".to_owned(),
            Stream::Mib(mb) => format!("{mb} MB"),
        }
    }
}

pub const PERF_PROFILE: &str = "perf_profile";
pub const SUBMIT_SPLIT: &str = "submit_split";
pub const HEAP_SPAN_CACHE: &str = "heap_span_cache";
pub const FAST_BIND: &str = "fast_bind";
pub const DRAWN_PIPELINE_LIMIT: &str = "drawn_pipeline_limit";
pub const STREAM_BUDGET: &str = "stream_budget";

/// Every key, with the variable that sets it.
pub const KEYS: [(&str, &str); 6] = [
    (PERF_PROFILE, "LARP_PERF_PROFILE"),
    (SUBMIT_SPLIT, "LARP_SUBMIT_SPLIT"),
    (HEAP_SPAN_CACHE, "LARP_HEAP_SPAN_CACHE"),
    (FAST_BIND, "LARP_FAST_BIND"),
    (DRAWN_PIPELINE_LIMIT, "LARP_DRAWN_PIPELINE_LIMIT"),
    (STREAM_BUDGET, "LARP_STREAM_BUDGET"),
];

/// The variable of a switch or of the limit.
fn var_of(key: &str) -> &'static str {
    KEYS.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| v)
}

/// The raw values of one source, by key (only keys of [`KEYS`]).
pub type Raw = BTreeMap<&'static str, String>;

/// What each source gives.
#[derive(Default)]
pub struct Sources {
    pub cli: Raw,
    pub env: Raw,
    pub menu: Raw,
    pub ini: Raw,
}

/// A value that leaves the choice to the next source.
fn inherits(v: &str) -> bool {
    let v = v.trim();
    v.is_empty() || ["default", "inherit", "heredar"].iter().any(|w| v.eq_ignore_ascii_case(w))
}

/// A switch's value from the menu or `options.ini`.
fn parse_switch(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" | "si" | "sí" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// A switch's variable as the layer reads it (`larp_gpu` `env_opt_in`):
/// on with `1`, `on`, `true` or `yes`, off with anything else.
fn env_switch(v: &str) -> bool {
    let v = v.trim();
    ["1", "on", "true", "yes"].iter().any(|w| v.eq_ignore_ascii_case(w))
}

fn parse_limit(v: &str) -> Option<Limit> {
    let v = v.trim();
    if ["unlimited", "none", "sin-limite", "sin limite"].iter().any(|w| v.eq_ignore_ascii_case(w)) {
        return Some(Limit::Unlimited);
    }
    v.parse::<u64>().ok().map(Limit::Count)
}

/// The resolved options, each with where it came from.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    pub profile: (Profile, Origin),
    pub submit_split: (bool, Origin),
    pub heap_span_cache: (bool, Origin),
    pub fast_bind: (bool, Origin),
    pub drawn_limit: (Limit, Origin),
    pub stream: (Stream, Origin),
    /// Values that were not understood (and were passed over).
    pub warnings: Vec<String>,
}

/// The first source that gives `key` a value `parse` understands; a value
/// it does not understand is noted and passed over.
fn first<T>(
    s: &Sources,
    key: &str,
    warnings: &mut Vec<String>,
    parse: impl Fn(Origin, &str) -> Option<T>,
) -> Option<(T, Origin)> {
    for (origin, raw) in [(Origin::Cli, &s.cli), (Origin::Env, &s.env), (Origin::Menu, &s.menu), (Origin::Ini, &s.ini)] {
        let Some(v) = raw.get(key) else { continue };
        if inherits(v) {
            continue;
        }
        match parse(origin, v) {
            Some(t) => return Some((t, origin)),
            None => warnings.push(format!("{key} = {v} ({}): not understood, passed over", origin.name())),
        }
    }
    None
}

/// Resolves every option from `s`.
pub fn resolve(s: &Sources) -> Resolved {
    let mut warnings = Vec::new();
    let profile = first(s, PERF_PROFILE, &mut warnings, |_, v| Profile::parse(v)).unwrap_or((Profile::Stock, Origin::Default));
    // A profile some source chose; with none, the binary's defaults stand.
    let chosen = (profile.1 != Origin::Default).then_some(profile.0);
    let from_profile = |key: &str| chosen.and_then(|p| p.value(key));
    let switch = |key: &str, warnings: &mut Vec<String>| {
        first(s, key, warnings, |origin, v| if origin == Origin::Env { Some(env_switch(v)) } else { parse_switch(v) })
            .or_else(|| from_profile(key).and_then(parse_switch).map(|b| (b, Origin::Profile)))
            .unwrap_or((false, Origin::Default))
    };
    let submit_split = switch(SUBMIT_SPLIT, &mut warnings);
    let heap_span_cache = switch(HEAP_SPAN_CACHE, &mut warnings);
    let fast_bind = switch(FAST_BIND, &mut warnings);
    let drawn_limit = first(s, DRAWN_PIPELINE_LIMIT, &mut warnings, |_, v| parse_limit(v))
        .or_else(|| from_profile(DRAWN_PIPELINE_LIMIT).and_then(parse_limit).map(|l| (l, Origin::Profile)))
        .unwrap_or((Limit::Unlimited, Origin::Default));
    let stream = first(s, STREAM_BUDGET, &mut warnings, |_, v| Stream::parse(v)).unwrap_or((Stream::Title, Origin::Default));
    Resolved { profile, submit_split, heap_span_cache, fast_bind, drawn_limit, stream, warnings }
}

/// The keys of [`KEYS`] in an `options.ini` text: `key = value` lines,
/// `;` or `#` starting a comment; other keys (the launcher's own) are left.
pub fn ini_values(text: &str) -> Raw {
    let mut out = Raw::new();
    for line in text.lines() {
        let t = line.split([';', '#']).next().unwrap_or("").trim();
        let Some((k, v)) = t.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        if let Some(&(key, _)) = KEYS.iter().find(|(key, _)| *key == k) {
            out.insert(key, v.trim().to_owned());
        }
    }
    out
}

/// The variables of [`KEYS`] the environment sets, and `LARP_AUTO_VRAM_BUDGET=1`
/// as `LARP_STREAM_BUDGET=auto` where that is not set.
pub fn env_values(get: impl Fn(&str) -> Option<String>) -> Raw {
    let mut out = Raw::new();
    for (key, var) in KEYS {
        if let Some(v) = get(var).filter(|v| !v.trim().is_empty()) {
            out.insert(key, v);
        }
    }
    if !out.contains_key(STREAM_BUDGET) && get("LARP_AUTO_VRAM_BUDGET").is_some_and(|v| v.trim() == "1") {
        out.insert(STREAM_BUDGET, "auto".to_owned());
    }
    out
}

/// What the variables of the switches and the limit are set to for the
/// layer to read: only where the environment did not set them and a source
/// (the command line, the menu, `options.ini` or the profile) chose; the
/// default leaves them unset.
pub fn to_set(r: &Resolved) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let set = |origin: Origin| !matches!(origin, Origin::Env | Origin::Default);
    for (key, (on, origin)) in [(SUBMIT_SPLIT, r.submit_split), (HEAP_SPAN_CACHE, r.heap_span_cache), (FAST_BIND, r.fast_bind)] {
        if set(origin) {
            out.push((var_of(key), if on { "1" } else { "0" }.to_owned()));
        }
    }
    if set(r.drawn_limit.1) {
        let v = match r.drawn_limit.0 {
            Limit::Unlimited => "unlimited".to_owned(),
            Limit::Count(n) => n.to_string(),
        };
        out.push((var_of(DRAWN_PIPELINE_LIMIT), v));
    }
    out
}

/// The lines for the log: each option's value and where it came from.
pub fn lines(r: &Resolved) -> Vec<String> {
    let from = |origin: Origin| match origin {
        Origin::Profile => format!("profile {}", r.profile.0.name()),
        o => o.name().to_owned(),
    };
    let on = |b: bool| if b { "on" } else { "off" };
    let mut out = vec![
        format!(
            "perf           order: command line > LARP_* > F10 > options.ini > profile > default; nothing here changes the picture"
        ),
        format!("perf           {PERF_PROFILE} = {} ({})", r.profile.0.name(), r.profile.1.name()),
        format!("perf           {SUBMIT_SPLIT} = {} ({})", on(r.submit_split.0), from(r.submit_split.1)),
        format!("perf           {HEAP_SPAN_CACHE} = {} ({})", on(r.heap_span_cache.0), from(r.heap_span_cache.1)),
        format!("perf           {FAST_BIND} = {} ({})", on(r.fast_bind.0), from(r.fast_bind.1)),
        format!(
            "perf           {DRAWN_PIPELINE_LIMIT} = {} ({}; Windows commit and card memory guards on)",
            match r.drawn_limit.0 {
                Limit::Unlimited => "no count".to_owned(),
                Limit::Count(n) => n.to_string(),
            },
            from(r.drawn_limit.1)
        ),
        format!("perf           {STREAM_BUDGET} = {} ({})", r.stream.0.shown(), from(r.stream.1)),
    ];
    if let Stream::Mib(mb) = r.stream.0
        && mb < LOW_STREAM_MB
    {
        out.push(format!(
            "perf           warning: a streaming budget of {mb} MB is low: the game drops texture detail to fit it, and textures may load and drop in turn"
        ));
    }
    for w in &r.warnings {
        out.push(format!("perf           warning: {w}"));
    }
    out
}

/// Under this many MB a chosen streaming budget is warned about.
const LOW_STREAM_MB: u64 = 3000;

/// What the menu shows for each key as resolved at this start.
pub fn effective(r: &Resolved) -> Vec<(&'static str, String, &'static str)> {
    let on = |b: bool| if b { "on" } else { "off" }.to_owned();
    let origin = |o: Origin| o.name();
    vec![
        (PERF_PROFILE, r.profile.0.name().to_owned(), origin(r.profile.1)),
        (SUBMIT_SPLIT, on(r.submit_split.0), origin(r.submit_split.1)),
        (HEAP_SPAN_CACHE, on(r.heap_span_cache.0), origin(r.heap_span_cache.1)),
        (FAST_BIND, on(r.fast_bind.0), origin(r.fast_bind.1)),
        (
            DRAWN_PIPELINE_LIMIT,
            match r.drawn_limit.0 {
                Limit::Unlimited => "unlimited".to_owned(),
                Limit::Count(n) => n.to_string(),
            },
            origin(r.drawn_limit.1),
        ),
        (
            STREAM_BUDGET,
            match r.stream.0 {
                Stream::Title => "title".to_owned(),
                Stream::Auto => "auto".to_owned(),
                Stream::Mib(mb) => format!("{mb} MB"),
            },
            origin(r.stream.1),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pairs: &[(&'static str, &str)]) -> Raw {
        pairs.iter().map(|&(k, v)| (k, v.to_owned())).collect()
    }

    #[test]
    fn with_nothing_set_everything_is_the_binarys_default() {
        let r = resolve(&Sources::default());
        assert_eq!(r.profile, (Profile::Stock, Origin::Default));
        assert_eq!(r.submit_split, (false, Origin::Default));
        assert_eq!(r.heap_span_cache, (false, Origin::Default));
        assert_eq!(r.fast_bind, (false, Origin::Default));
        assert_eq!(r.drawn_limit, (Limit::Unlimited, Origin::Default));
        assert_eq!(r.stream, (Stream::Title, Origin::Default));
        assert!(to_set(&r).is_empty());
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn each_source_goes_before_the_next() {
        let all = |v: &str| raw(&[(SUBMIT_SPLIT, v)]);
        let s = Sources { cli: Raw::new(), env: all("0"), menu: all("1"), ini: all("1") };
        assert_eq!(resolve(&s).submit_split, (false, Origin::Env), "an explicit 0 in the environment wins over F10");
        let s = Sources { cli: Raw::new(), env: Raw::new(), menu: all("0"), ini: all("1") };
        assert_eq!(resolve(&s).submit_split, (false, Origin::Menu));
        let s = Sources { cli: Raw::new(), env: Raw::new(), menu: all("default"), ini: all("1") };
        assert_eq!(resolve(&s).submit_split, (true, Origin::Ini), "F10's inherit leaves it to options.ini");
        let s = Sources {
            ini: raw(&[(PERF_PROFILE, "optimizado")]),
            menu: raw(&[(FAST_BIND, "off")]),
            ..Sources::default()
        };
        let r = resolve(&s);
        assert_eq!(r.profile, (Profile::Optimized, Origin::Ini));
        assert_eq!(r.submit_split, (true, Origin::Profile));
        assert_eq!(r.heap_span_cache, (true, Origin::Profile));
        assert_eq!(r.fast_bind, (false, Origin::Menu), "a row of its own wins over the profile");
        let s = Sources {
            cli: raw(&[(PERF_PROFILE, "stock")]),
            env: raw(&[(PERF_PROFILE, "optimizado")]),
            menu: raw(&[(PERF_PROFILE, "bajos-recursos")]),
            ..Sources::default()
        };
        assert_eq!(resolve(&s).profile, (Profile::Stock, Origin::Cli));
    }

    #[test]
    fn profiles_set_only_the_switches_and_the_limit() {
        for (name, want) in [
            ("stock", [false, false, false]),
            ("optimizado", [true, true, true]),
            ("bajos-recursos", [false, true, true]),
        ] {
            let r = resolve(&Sources { menu: raw(&[(PERF_PROFILE, name)]), ..Sources::default() });
            assert_eq!([r.submit_split.0, r.heap_span_cache.0, r.fast_bind.0], want, "{name}");
            assert_eq!(r.stream, (Stream::Title, Origin::Default), "{name} leaves the streaming budget alone");
        }
        let low = resolve(&Sources { ini: raw(&[(PERF_PROFILE, "Low-Resources")]), ..Sources::default() });
        assert_eq!(low.drawn_limit, (Limit::Count(1000), Origin::Profile));
        let opt = resolve(&Sources { ini: raw(&[(PERF_PROFILE, "optimized")]), ..Sources::default() });
        assert_eq!(opt.drawn_limit, (Limit::Unlimited, Origin::Profile));
    }

    #[test]
    fn the_variables_are_set_only_for_what_a_source_chose() {
        let s = Sources {
            env: raw(&[(SUBMIT_SPLIT, "0")]),
            menu: raw(&[(PERF_PROFILE, "bajos-recursos"), (DRAWN_PIPELINE_LIMIT, "0")]),
            ..Sources::default()
        };
        let set = to_set(&resolve(&s));
        assert_eq!(
            set,
            [
                ("LARP_HEAP_SPAN_CACHE", "1".to_owned()),
                ("LARP_FAST_BIND", "1".to_owned()),
                ("LARP_DRAWN_PIPELINE_LIMIT", "0".to_owned()),
            ]
        );
    }

    #[test]
    fn the_streaming_budget_is_the_titles_unless_auto_or_a_number_is_chosen() {
        let r = resolve(&Sources { ini: raw(&[(STREAM_BUDGET, "default")]), ..Sources::default() });
        assert_eq!(r.stream, (Stream::Title, Origin::Default));
        let r = resolve(&Sources { menu: raw(&[(STREAM_BUDGET, "auto")]), ini: raw(&[(STREAM_BUDGET, "2500")]), ..Sources::default() });
        assert_eq!(r.stream, (Stream::Auto, Origin::Menu));
        let r = resolve(&Sources { ini: raw(&[(STREAM_BUDGET, "2500")]), ..Sources::default() });
        assert_eq!(r.stream, (Stream::Mib(2500), Origin::Ini));
        assert!(lines(&r).iter().any(|l| l.contains("warning") && l.contains("2500 MB")));
        let r = resolve(&Sources { cli: raw(&[(STREAM_BUDGET, "title")]), menu: raw(&[(STREAM_BUDGET, "2000")]), ..Sources::default() });
        assert_eq!(r.stream, (Stream::Title, Origin::Cli));
        let env = env_values(|v| (v == "LARP_AUTO_VRAM_BUDGET").then(|| "1".to_owned()));
        assert_eq!(env.get(STREAM_BUDGET).map(String::as_str), Some("auto"));
        assert_eq!(Stream::parse("0"), None);
        assert_eq!(Stream::parse("3200"), Some(Stream::Mib(3200)));
    }

    #[test]
    fn values_not_understood_are_noted_and_passed_over() {
        let s = Sources {
            menu: raw(&[(SUBMIT_SPLIT, "maybe"), (DRAWN_PIPELINE_LIMIT, "lots"), (PERF_PROFILE, "turbo")]),
            ini: raw(&[(SUBMIT_SPLIT, "on")]),
            ..Sources::default()
        };
        let r = resolve(&s);
        assert_eq!(r.submit_split, (true, Origin::Ini));
        assert_eq!(r.drawn_limit, (Limit::Unlimited, Origin::Default));
        assert_eq!(r.profile, (Profile::Stock, Origin::Default));
        assert_eq!(r.warnings.len(), 3);
    }

    #[test]
    fn options_ini_gives_only_its_known_keys() {
        let text = "; comment\r\nframe_rate = 60\r\nstream_budget = default\r\nPERF_PROFILE = optimizado ; mine\r\n# x = 1\r\ndrawn_pipeline_limit=500\r\n";
        let v = ini_values(text);
        assert_eq!(
            v,
            raw(&[(STREAM_BUDGET, "default"), (PERF_PROFILE, "optimizado"), (DRAWN_PIPELINE_LIMIT, "500")])
        );
    }
}
