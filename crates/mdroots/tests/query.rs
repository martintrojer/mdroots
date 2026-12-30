//! `mdroots::query`: tag expressions and dates in the syntax of
//! [zk](https://github.com/zk-org/zk), and `Workspace::query` on in-memory
//! roots (`MemFs` with a `FakeProbe` holding the same files). Link-graph
//! filters backed by the graph module (orphan, missing backlink, related)
//! are tested with the CLI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mdroots::query::{
    NoteQuery, SortKey, TagExpr, day_range, format_rfc3339, parse_date, parse_sort,
};
use mdroots::{ErrorKind, Freshness, IndexMode, NoEnumerator, Options, Workspace};
use mdroots_core::MemFs;
use mdroots_roots::probe::{FakeProbe, MountInfo};

fn tags(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// --- tag expressions -------------------------------------------------------

#[test]
fn tag_expressions_follow_zk() {
    // (expression, note tags, matches)
    let table: &[(&str, &[&str], bool)] = &[
        ("a", &["a"], true),
        ("a", &["b"], false),
        ("a", &[], false),
        ("#a", &["a"], true),
        ("A", &["a"], true),
        ("a", &["A"], true),
        // comma: and
        ("a, b", &["a", "b"], true),
        ("a, b", &["a"], false),
        ("a,b,c", &["c", "b", "a"], true),
        // OR and |: or
        ("a OR b", &["b"], true),
        ("a|b", &["a"], true),
        ("a | b", &["c"], false),
        // lowercase "or" is part of a name, not a keyword
        ("a or b", &["a"], false),
        ("a or b", &["a or b"], true),
        // NOT and -: not
        ("NOT a", &["b"], true),
        ("NOT a", &["a"], false),
        ("-a", &[], true),
        ("-#a", &["A"], false),
        ("not", &["not"], true),
        // OR binds tighter than the comma
        ("inbox OR todo, NOT done", &["todo"], true),
        ("inbox OR todo, NOT done", &["todo", "done"], false),
        ("inbox OR todo, NOT done", &["done"], false),
        ("a, b OR c", &["a", "c"], true),
        ("a, b OR c", &["b", "c"], false),
        // globs
        ("year/201*", &["year/2019"], true),
        ("year/201*", &["year/2020"], false),
        ("year/201?", &["year/2015"], true),
        ("year/201?", &["year/201"], false),
        ("*", &["x"], true),
        ("*", &[], false),
        ("Proj*", &["project"], true),
        ("*a*b", &["xxaxxb"], true),
        ("*a*b", &["xxaxxbx"], false),
        ("café", &["CAFÉ"], true),
    ];
    for (expr, note, want) in table {
        let e = TagExpr::parse(expr).unwrap_or_else(|e| panic!("{expr}: {e}"));
        assert_eq!(e.matches(&tags(note)), *want, "{expr:?} on {note:?}");
    }
}

#[test]
fn tag_expressions_take_and_and_parentheses() {
    let table: &[(&str, &[&str], bool)] = &[
        // AND: the same as a comma
        ("career AND projects", &["career", "projects"], true),
        ("career AND projects", &["career"], false),
        ("career AND NOT projects", &["career"], true),
        ("career AND NOT projects", &["career", "projects"], false),
        ("a AND b, c", &["a", "b", "c"], true),
        // lowercase "and" stays part of a name
        ("a and b", &["a and b"], true),
        // parentheses group
        ("(xt26)", &["xt26"], true),
        ("(xt26)", &["career"], false),
        ("(a OR b), NOT c", &["b"], true),
        ("(a OR b), NOT c", &["b", "c"], false),
        ("(a OR b) AND NOT c", &["a"], true),
        ("a OR (b, c)", &["b", "c"], true),
        ("a OR (b, c)", &["b"], false),
        ("a OR (b, c)", &["a"], true),
        ("NOT (a OR b)", &["c"], true),
        ("NOT (a OR b)", &["a"], false),
        ("-(a, b)", &["a"], true),
        ("-(a, b)", &["a", "b"], false),
        ("((a))", &["a"], true),
        // tabs separate keywords like spaces
        ("a\tAND\tb", &["a", "b"], true),
        ("a AND\tb", &["a"], false),
        ("a\tOR\tb", &["b"], true),
        ("NOT\ta", &["b"], true),
        // keyword-shaped names stay names
        ("ANDROID", &["android"], true),
        ("ORANGE, NOTES", &["orange", "notes"], true),
        // a negated tag inside an or group is fine with parentheses
        ("a OR (NOT b)", &[], true),
        ("a OR (NOT b)", &["b"], false),
    ];
    for (expr, note, want) in table {
        let e = TagExpr::parse(expr).unwrap_or_else(|e| panic!("{expr}: {e}"));
        assert_eq!(e.matches(&tags(note)), *want, "{expr:?} on {note:?}");
    }
}

#[test]
fn tag_expression_syntax_errors() {
    let table: &[(&str, &str)] = &[
        ("(a", "column 2: expected )"),
        ("a)", "column 1: unexpected )"),
        ("()", "column 1: expected a tag"),
        ("a AND", "column 5: expected a tag"),
        ("AND a", "column 0: expected a tag"),
        ("a AND OR b", "column 6: expected a tag"),
    ];
    for (expr, want) in table {
        assert_eq!(TagExpr::parse(expr).unwrap_err(), *want, "{expr:?}");
    }
}

#[test]
fn tag_expression_errors_name_a_column() {
    let table: &[(&str, &str)] = &[
        ("", "column 0: expected a tag"),
        ("a,", "column 2: expected a tag"),
        ("a, ", "column 3: expected a tag"),
        ("a OR ", "column 5: expected a tag"),
        ("a, -", "column 4: expected a tag"),
        ("a OR NOT b", "column 9: cannot negate a tag in an OR group"),
        ("x, -a|b", "column 4: cannot negate a tag in an OR group"),
    ];
    for (expr, want) in table {
        assert_eq!(TagExpr::parse(expr).unwrap_err(), *want, "{expr:?}");
    }
}

// --- dates -----------------------------------------------------------------

/// Seconds since the epoch as a time.
fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// 2026-10-10T12:30:00Z, a Saturday.
const NOW: u64 = 1_791_635_400;
const DAY: u64 = 86_400;
/// 2026-10-10T00:00:00Z.
const TODAY: u64 = NOW - 12 * 3600 - 30 * 60;

#[test]
fn absolute_dates() {
    let now = at(NOW);
    let table: &[(&str, u64)] = &[
        ("1970-01-01", 0),
        ("2026-10-10", TODAY),
        ("2026", 1_767_225_600),
        ("2026-10", TODAY - 9 * DAY),
        ("2024-02-29", 1_709_164_800),
        ("2026-10-10T12:30", NOW),
        ("2026-10-10 12:30", NOW),
        ("2026-10-10T12:30:00", NOW),
        ("2026-10-10T12:30:00Z", NOW),
        ("2026-10-10t12:30:00z", NOW),
        ("2026-10-10T14:30:00+02:00", NOW),
        ("2026-10-10T07:30:00-05:00", NOW),
        (" 2026-10-10 ", TODAY),
    ];
    for (s, want) in table {
        assert_eq!(parse_date(s, now), Ok(at(*want)), "{s:?}");
    }
    assert_eq!(
        parse_date("2026-10-10T12:30:00.25Z", now),
        Ok(at(NOW) + Duration::from_millis(250))
    );
    assert_eq!(
        parse_date("1969-12-31", now),
        Ok(UNIX_EPOCH - Duration::from_secs(DAY))
    );
}

#[test]
fn relative_dates() {
    let now = at(NOW);
    let table: &[(&str, u64)] = &[
        ("now", NOW),
        ("today", TODAY),
        ("Today", TODAY),
        ("yesterday", TODAY - DAY),
        ("2 days ago", NOW - 2 * DAY),
        ("1 day ago", NOW - DAY),
        ("an hour ago", NOW - 3600),
        ("3 weeks ago", NOW - 21 * DAY),
        ("last week", NOW - 7 * DAY),
        ("last two weeks", NOW - 14 * DAY),
        ("last 7 days", NOW - 7 * DAY),
        ("last 30 days", NOW - 30 * DAY),
        ("7d", NOW - 7 * DAY),
        ("2w", NOW - 14 * DAY),
        // 2026-09-10T12:30Z and 2025-10-10T12:30Z
        ("last month", NOW - 30 * DAY),
        ("1 year ago", NOW - 365 * DAY),
        // Saturday today: the previous Monday, and a week back for Saturday
        ("last monday", TODAY - 5 * DAY),
        ("last friday", TODAY - DAY),
        ("last saturday", TODAY - 7 * DAY),
    ];
    for (s, want) in table {
        assert_eq!(parse_date(s, now), Ok(at(*want)), "{s:?}");
    }
}

#[test]
fn months_back_clamp_the_day() {
    // 2026-03-31T00:00Z, one month back: 2026-02-28.
    let mar31 = parse_date("2026-03-31", at(0)).unwrap();
    assert_eq!(
        parse_date("last month", mar31),
        parse_date("2026-02-28", at(0))
    );
}

/// The latest (`later`) or earliest representable time, found by probing.
fn extreme(later: bool) -> SystemTime {
    let step = |t: SystemTime, d| {
        if later {
            t.checked_add(d)
        } else {
            t.checked_sub(d)
        }
    };
    let mut t = UNIX_EPOCH;
    let steps = (0..64)
        .rev()
        .map(|i| Duration::from_secs(1 << i))
        .chain((0..30).rev().map(|i| Duration::from_nanos(1 << i)));
    for d in steps {
        while let Some(n) = step(t, d) {
            t = n;
        }
    }
    t
}

#[test]
fn relative_dates_at_the_ends_of_time_never_panic() {
    let min = extreme(false);
    let max = extreme(true);
    // A `now` parse_date itself returns, a day and a bit above `min`.
    let far_back = parse_date("106751991167300 days ago", UNIX_EPOCH).unwrap();
    let mut nows = vec![min, max, far_back];
    for k in [1, 59, 3600, DAY - 1, DAY, DAY + 1, 8 * DAY] {
        nows.extend(min.checked_add(Duration::from_secs(k)));
        nows.extend(max.checked_sub(Duration::from_secs(k)));
    }
    for now in nows {
        for s in [
            "now",
            "today",
            "yesterday",
            "last monday",
            "last saturday",
            "2 days ago",
            "0 days ago",
            "an hour ago",
            "last month",
            "1 year ago",
        ] {
            if let Ok(t) = parse_date(s, now) {
                assert!(t <= now, "{s:?} at {now:?} is {t:?}, after now");
            }
        }
    }
    assert_eq!(parse_date("now", min), Ok(min));
    assert_eq!(parse_date("now", max), Ok(max));
    // A zero count is `now` itself, even at the minimum time, where whole
    // seconds round away from zero.
    assert_eq!(parse_date("0 days ago", min), Ok(min));
    assert!(parse_date("yesterday", far_back).is_err());
    assert!(parse_date("yesterday", min).is_err());
    assert!(parse_date("today", max).is_ok());
}

#[test]
fn bad_dates_are_errors() {
    for s in [
        "",
        "soon",
        "2026-13-01",
        "2026-02-30",
        "2025-02-29",
        "2026-1-1",
        "2026-10-10T25:00",
        "2026-10-10T12:30+0200",
        "2026-10-10X12:30",
        "last fortnight",
        "x days ago",
        // A multibyte last character, not a `d`/`w` suffix.
        "é",
        "7é",
        // Too far back to represent.
        "9223372036854775807 months ago",
        "last 9223372036854775807 months",
        "768614336404564650 years ago",
        "9223372036854775807 years ago",
        "9223372036854775807 days ago",
        "9223372036854775807d",
        "2026-10-10T12:30+99:99",
        "2026-10-10T12:30+-1:00",
    ] {
        assert!(parse_date(s, at(NOW)).is_err(), "{s:?}");
    }
}

#[test]
fn rfc3339_formats_whole_utc_seconds() {
    let table: &[(SystemTime, &str)] = &[
        (at(0), "1970-01-01T00:00:00Z"),
        (at(NOW), "2026-10-10T12:30:00Z"),
        (at(1_709_211_900), "2024-02-29T13:05:00Z"),
        (at(NOW) + Duration::from_millis(999), "2026-10-10T12:30:00Z"),
        (UNIX_EPOCH - Duration::from_secs(1), "1969-12-31T23:59:59Z"),
        // Rounded down, not toward the epoch.
        (
            UNIX_EPOCH - Duration::from_millis(500),
            "1969-12-31T23:59:59Z",
        ),
    ];
    for (t, want) in table {
        assert_eq!(format_rfc3339(*t), *want);
        assert_eq!(
            parse_date(want, at(NOW)).map(format_rfc3339).as_deref(),
            Ok(*want)
        );
    }
}

#[test]
fn rfc3339_round_trips_only_four_digit_years() {
    for s in ["0000-01-01T00:00:00Z", "9999-12-31T23:59:59Z"] {
        assert_eq!(parse_date(s, at(NOW)).map(format_rfc3339).as_deref(), Ok(s));
    }
    let y10k = parse_date("9999-12-31T23:59:59-00:01", at(NOW)).unwrap();
    assert_eq!(format_rfc3339(y10k), "10000-01-01T00:00:59Z");
    assert!(parse_date(&format_rfc3339(y10k), at(NOW)).is_err());
    let bc = parse_date("0000-01-01T00:00:00+00:01", at(NOW)).unwrap();
    assert_eq!(format_rfc3339(bc), "-001-12-31T23:59:00Z");
    assert!(parse_date(&format_rfc3339(bc), at(NOW)).is_err());
}

#[test]
fn day_range_is_one_utc_day() {
    assert_eq!(
        day_range("2026-10-10T12:30Z", at(NOW)),
        Ok((at(TODAY), at(TODAY + DAY)))
    );
    assert_eq!(
        day_range("yesterday", at(NOW)),
        Ok((at(TODAY - DAY), at(TODAY)))
    );
}

#[test]
fn sort_keys_follow_zk() {
    let table: &[(&str, (SortKey, bool))] = &[
        ("title", (SortKey::Title, true)),
        ("t", (SortKey::Title, true)),
        ("title-", (SortKey::Title, false)),
        ("path", (SortKey::Path, true)),
        ("p-", (SortKey::Path, false)),
        ("created", (SortKey::Created, false)),
        ("c+", (SortKey::Created, true)),
        ("modified", (SortKey::Modified, false)),
        ("m", (SortKey::Modified, false)),
        ("Modified+", (SortKey::Modified, true)),
    ];
    for (s, want) in table {
        assert_eq!(parse_sort(s), Ok(*want), "{s:?}");
    }
    assert!(parse_sort("random").is_err());
}

// --- Workspace::query ------------------------------------------------------

/// Written in this order, so each note's (in-memory) mtime is later than
/// the previous one's: b, a, c, d, e, idx.
const VAULT: &[(&str, &str)] = &[
    ("/v/.mdroots", ""),
    (
        "/v/b.md",
        "---\ntitle: Beta\ndate: 2026-01-15\ntags: [work]\n---\nLinks [[a]].\n",
    ),
    (
        "/v/a.md",
        "---\ntitle: alpha\ncreated: 2026-03-01T10:00:00Z\ntags: [Work, year/2019]\n---\n\
         The quick brown fox. [[b]] [[c]]\n",
    ),
    ("/v/sub/c.md", "# Gamma\n\nquick notes #todo\n`[[d]]`\n"),
    ("/v/sub/deep/d.md", "# delta\n\n#inbox #done\n[[c]] [[d]]\n"),
    ("/v/e.md", "---\ntitle: Epsilon\ndate: soon\n---\nplain\n"),
    ("/v/idx.md", "# Index\n\n[[e]]\n"),
];

fn vault() -> Workspace {
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in VAULT {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let ws = Workspace::open_for(Path::new("/v/a.md"), opts).unwrap();
    assert_eq!(ws.freshness(), Freshness::Fresh);
    ws
}

/// The file names of the notes `q` returns, in order.
fn names(ws: &Workspace, q: &NoteQuery) -> Vec<String> {
    ws.query(q)
        .unwrap()
        .into_iter()
        .map(|n| n.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

fn tag(s: &str) -> TagExpr {
    TagExpr::parse(s).unwrap()
}

#[test]
fn no_filter_returns_every_note_by_title() {
    let ws = vault();
    // alpha, Beta, delta, Epsilon, Gamma, Index: case-insensitive A–Z
    assert_eq!(
        names(&ws, &NoteQuery::default()),
        ["a.md", "b.md", "d.md", "e.md", "c.md", "idx.md"]
    );
}

#[test]
fn sort_keys_and_directions() {
    let ws = vault();
    let sorted = |key, asc| {
        let mut q = NoteQuery::default();
        q.sort = Some((key, asc));
        names(&ws, &q)
    };
    assert_eq!(
        sorted(SortKey::Title, false),
        ["idx.md", "c.md", "e.md", "d.md", "b.md", "a.md"]
    );
    assert_eq!(
        sorted(SortKey::Path, true),
        ["a.md", "b.md", "e.md", "idx.md", "c.md", "d.md"]
    );
    assert_eq!(
        sorted(SortKey::Path, false),
        ["d.md", "c.md", "idx.md", "e.md", "b.md", "a.md"]
    );
    // newest first by default (written b, a, c, d, e, idx)
    let (key, asc) = parse_sort("modified").unwrap();
    assert_eq!(
        sorted(key, asc),
        ["idx.md", "e.md", "d.md", "c.md", "a.md", "b.md"]
    );
    assert_eq!(
        sorted(SortKey::Modified, true),
        ["b.md", "a.md", "c.md", "d.md", "e.md", "idx.md"]
    );
    // only a and b have a parseable created date; the rest follow by title
    let (key, asc) = parse_sort("created").unwrap();
    assert_eq!(
        sorted(key, asc),
        ["a.md", "b.md", "d.md", "e.md", "c.md", "idx.md"]
    );
    assert_eq!(
        sorted(SortKey::Created, true),
        ["b.md", "a.md", "d.md", "e.md", "c.md", "idx.md"]
    );
}

#[test]
fn limit_applies_after_the_sort() {
    let ws = vault();
    let mut q = NoteQuery::default();
    q.limit = Some(2);
    assert_eq!(names(&ws, &q), ["a.md", "b.md"]);
    q.sort = Some((SortKey::Modified, false));
    assert_eq!(names(&ws, &q), ["idx.md", "e.md"]);
    q.limit = Some(0);
    assert!(names(&ws, &q).is_empty());
    q.limit = Some(100);
    assert_eq!(names(&ws, &q).len(), 6);
}

#[test]
fn paths_and_exclude_are_prefixes() {
    let ws = vault();
    let mut q = NoteQuery::default();
    q.paths = vec![p("/v/sub")];
    assert_eq!(names(&ws, &q), ["d.md", "c.md"]);
    q.exclude = vec![p("/v/sub/deep")];
    assert_eq!(names(&ws, &q), ["c.md"]);
    // a file path; and a prefix is a whole component (not "/v/su")
    q = NoteQuery::default();
    q.paths = vec![p("/v/a.md"), p("/v/su")];
    assert_eq!(names(&ws, &q), ["a.md"]);
    q = NoteQuery::default();
    q.exclude = vec![p("/v/sub"), p("/v/idx.md")];
    assert_eq!(names(&ws, &q), ["a.md", "b.md", "e.md"]);
}

#[test]
fn tag_filters_and_tagless() {
    let ws = vault();
    let mut q = NoteQuery::default();
    q.tag = vec![tag("work")];
    assert_eq!(names(&ws, &q), ["a.md", "b.md"]);
    q.tag = vec![tag("work"), tag("year/201*")];
    assert_eq!(names(&ws, &q), ["a.md"]);
    q.tag = vec![tag("todo OR inbox, -done")];
    assert_eq!(names(&ws, &q), ["c.md"]);
    q.tag = vec![tag("NOT work")];
    assert_eq!(names(&ws, &q), ["d.md", "e.md", "c.md", "idx.md"]);
    q = NoteQuery::default();
    q.tagless = true;
    assert_eq!(names(&ws, &q), ["e.md", "idx.md"]);
}

#[test]
fn matching_uses_full_text() {
    let ws = vault();
    let mut q = NoteQuery::default();
    q.matching = Some("quick".into());
    assert_eq!(names(&ws, &q), ["a.md", "c.md"]);
    q.matching = Some("quick fox".into());
    assert_eq!(names(&ws, &q), ["a.md"]);
    q.matching = Some("nothing-here".into());
    assert!(names(&ws, &q).is_empty());
}

#[test]
fn created_bounds_use_the_frontmatter_date() {
    let ws = vault();
    let d = |s| parse_date(s, at(NOW)).unwrap();
    let mut q = NoteQuery::default();
    q.created_after = Some(d("2026-02-01"));
    assert_eq!(names(&ws, &q), ["a.md"]);
    q = NoteQuery::default();
    q.created_before = Some(d("2026-02-01"));
    assert_eq!(names(&ws, &q), ["b.md"]);
    // after is inclusive, before exclusive
    q.created_after = Some(d("2026-01-15"));
    assert_eq!(names(&ws, &q), ["b.md"]);
    q.created_before = Some(d("2026-01-15"));
    assert!(names(&ws, &q).is_empty());
    // a day range
    let (start, end) = day_range("2026-03-01", at(NOW)).unwrap();
    q.created_after = Some(start);
    q.created_before = Some(end);
    assert_eq!(names(&ws, &q), ["a.md"]);
}

#[test]
fn modified_bounds_use_the_file_time() {
    let ws = vault();
    let all = ws.query(&NoteQuery::default()).unwrap();
    let mtime = |name: &str| {
        all.iter()
            .find(|n| n.path.ends_with(name))
            .and_then(|n| n.modified)
            .unwrap()
    };
    let mut q = NoteQuery::default();
    q.modified_after = Some(mtime("d.md"));
    assert_eq!(names(&ws, &q), ["d.md", "e.md", "idx.md"]);
    q.modified_before = Some(mtime("idx.md"));
    assert_eq!(names(&ws, &q), ["d.md", "e.md"]);
}

#[test]
fn link_to_and_linked_by() {
    let ws = vault();
    let mut q = NoteQuery::default();
    // notes linking to c: a (d links to c too); d's [[d]] is a self-link
    q.link_to = vec![p("/v/sub/c.md")];
    assert_eq!(names(&ws, &q), ["a.md", "d.md"]);
    q.link_to = vec![p("/v/sub/deep/d.md")];
    // c's link to d is in code, d's own is a self-link
    assert!(names(&ws, &q).is_empty());
    q = NoteQuery::default();
    q.linked_by = vec![p("/v/a.md")];
    assert_eq!(names(&ws, &q), ["b.md", "c.md"]);
    // Repeated, every source must link: a and idx share no target, a and
    // d share c.
    q.linked_by = vec![p("/v/a.md"), p("/v/idx.md")];
    assert!(names(&ws, &q).is_empty());
    q.linked_by = vec![p("/v/a.md"), p("/v/sub/deep/d.md")];
    assert_eq!(names(&ws, &q), ["c.md"]);
    // combined with other filters
    q.linked_by = vec![p("/v/a.md")];
    q.tag = vec![tag("todo")];
    assert_eq!(names(&ws, &q), ["c.md"]);
}

#[test]
fn filters_combine() {
    let ws = vault();
    let mut q = NoteQuery::default();
    q.tag = vec![tag("work")];
    q.matching = Some("links".into());
    assert_eq!(names(&ws, &q), ["b.md"]);
    q.exclude = vec![p("/v/b.md")];
    assert!(names(&ws, &q).is_empty());
}

#[test]
fn graph_filters_on_a_lazy_root_are_unsupported() {
    let nfs = MountInfo {
        fs_type: "nfs".into(),
        from: "server:/export".into(),
        local: false,
        dev: 7,
    };
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in [("/net/a.md", "[[b]] #x"), ("/net/b.md", "")] {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let probe = probe.mount("/net", nfs);
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let ws = Workspace::open_for(Path::new("/net/a.md"), opts).unwrap();
    assert_eq!(ws.freshness(), Freshness::Lazy);

    // non-graph filters answer over the working set
    let mut q = NoteQuery::default();
    q.tag = vec![tag("x")];
    assert_eq!(names(&ws, &q), ["a.md"]);

    let graph: [fn(&mut NoteQuery); 5] = [
        |q| q.orphan = true,
        |q| q.missing_backlink = true,
        |q| q.link_to = vec![p("/net/b.md")],
        |q| q.linked_by = vec![p("/net/a.md")],
        |q| q.related = vec![p("/net/a.md")],
    ];
    for set in graph {
        let mut q = NoteQuery::default();
        set(&mut q);
        let err = ws.query(&q).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported, "{q:?}");
        // Even with limit = 0, validation still rejects graph filters on a lazy root.
        q.limit = Some(0);
        let err = ws.query(&q).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported, "{q:?} with limit=0");
    }
}

#[test]
fn path_sort_uses_component_order_with_limit() {
    // Component order puts `a/z.md` before `a-b.md` (whereas byte order puts
    // `-` (45) before `/` (47)).
    let files = [
        ("/v/.mdroots", ""),
        ("/v/a-b.md", "# Same\n"),
        ("/v/a/z.md", "# Same\n"),
    ];
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in files {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let ws = Workspace::open_for(Path::new("/v/a-b.md"), opts).unwrap();

    let mut q = NoteQuery::default();
    q.sort = Some((SortKey::Path, true));
    q.limit = Some(1);
    let got = ws.query(&q).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].path, p("/v/a/z.md"));

    // Final tie-break under Title desc also uses component Path order ascending.
    q.sort = Some((SortKey::Title, false));
    q.limit = Some(1);
    let got = ws.query(&q).unwrap();
    assert_eq!(got[0].path, p("/v/a/z.md"));
}

#[test]
fn desc_tie_breaks_stay_ascending_and_none_timestamps_sort_last() {
    let files = [
        ("/v/.mdroots", ""),
        ("/v/z.md", "---\ntitle: Same\ndate: 2026-01-10\n---\n"),
        ("/v/a.md", "---\ntitle: Same\ndate: 2026-01-10\n---\n"),
        ("/v/b.md", "---\ntitle: Beta\ndate: 2026-01-10\n---\n"),
        ("/v/none_b.md", "---\ntitle: Bravo\n---\n"),
        ("/v/none_a.md", "---\ntitle: Alpha\n---\n"),
    ];
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in files {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let ws = Workspace::open_for(Path::new("/v/a.md"), opts).unwrap();

    // Created DESC: dated notes tie on date -> title ASC (Beta, Same), then path ASC (a.md, z.md);
    // None timestamps sort LAST in both ASC and DESC, also ordered by title ASC.
    let mut q = NoteQuery::default();
    q.sort = Some((SortKey::Created, false));
    assert_eq!(
        names(&ws, &q),
        ["b.md", "a.md", "z.md", "none_a.md", "none_b.md"]
    );
    q.sort = Some((SortKey::Created, true));
    assert_eq!(
        names(&ws, &q),
        ["b.md", "a.md", "z.md", "none_a.md", "none_b.md"]
    );
}

#[test]
fn non_ascii_greek_sigma_tag_case_folding() {
    let files = [
        ("/v/.mdroots", ""),
        ("/v/upper.md", "---\ntags: [ΟΣ]\n---\n"),
        ("/v/final.md", "---\ntags: [ος]\n---\n"),
        ("/v/medial.md", "---\ntags: [οσ]\n---\n"),
    ];
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in files {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let ws = Workspace::open_for(Path::new("/v/upper.md"), opts).unwrap();

    // `"ΟΣ".to_lowercase() == "ος"` (final sigma), NOT `"οσ"`.
    let mut q = NoteQuery::default();
    q.tag = vec![tag("ος")];
    assert_eq!(names(&ws, &q), ["final.md", "upper.md"]);

    q.tag = vec![tag("οσ")];
    assert_eq!(names(&ws, &q), ["medial.md"]);

    q.tag = vec![tag("*ς")];
    assert_eq!(names(&ws, &q), ["final.md", "upper.md"]);
}

#[test]
fn overlay_modified_comes_from_disk_and_unsaved_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join(".mdroots"), "").unwrap();
    std::fs::write(root.join("saved.md"), "# Saved\n").unwrap();
    let ws = Workspace::open_at(&root, Options::default().index(IndexMode::Memory)).unwrap();

    let saved = root.join("saved.md");
    let unsaved = root.join("unsaved.md");
    ws.set_overlay(&saved, "# Saved Overlay\n").unwrap();
    ws.set_overlay(&unsaved, "# Unsaved Overlay\n").unwrap();

    let mut q = NoteQuery::default();
    q.sort = Some((SortKey::Modified, false));
    let desc = ws.query(&q).unwrap();
    assert_eq!(desc.len(), 2);
    assert_eq!(desc[0].path, saved);
    assert!(desc[0].modified.is_some());
    assert_eq!(desc[1].path, unsaved);
    assert!(desc[1].modified.is_none());

    // Unknown modified sorts last in ascending order too.
    q.sort = Some((SortKey::Modified, true));
    let asc = ws.query(&q).unwrap();
    assert_eq!(asc[0].path, saved);
    assert_eq!(asc[1].path, unsaved);
}

#[test]
fn created_falls_back_to_the_file_birth_time() {
    // No frontmatter date: the created filter uses the file's birth time.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.md"), "# A\n").unwrap();
    let ws = Workspace::open_at(&root, Options::default().index(IndexMode::Memory)).unwrap();
    let n = ws.notes().into_iter().next().unwrap();
    let Some(born) = n.created else {
        return; // This filesystem reports no birth time.
    };
    let mut q = NoteQuery::default();
    q.created_after = Some(born - Duration::from_secs(60));
    q.created_before = Some(born + Duration::from_secs(60));
    assert_eq!(ws.query(&q).unwrap().len(), 1);
    q.created_after = Some(born + Duration::from_secs(60));
    q.created_before = None;
    assert!(ws.query(&q).unwrap().is_empty());
}
