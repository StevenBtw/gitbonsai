//! Collection: GitHub GraphQL through `gh api graphql`.
//!
//! The only step with I/O. It queries in calendar quarters (at most 92
//! days), and splits a window in half whenever a repository list or a
//! contribution list may have been cut off, down to a single day. What still
//! can't be attributed feeds the trunk, and the window is recorded in
//! `truncated_windows`. A partial snapshot is never returned.

use std::collections::BTreeMap;
use std::process::Command;

use serde_json::{Value, json};

use crate::Error;
use crate::color::Rgb;
use crate::date::{Date, DateRange};
use crate::snapshot::{Day, SCHEMA, Snapshot};

/// The most repositories GitHub returns per contribution list.
pub const MAX_REPOSITORIES: usize = 100;

const USER_QUERY: &str = "query($login:String!){user(login:$login){login databaseId contributionsCollection{contributionYears}}}";

const WINDOW_QUERY: &str = "query($login:String!,$from:DateTime!,$to:DateTime!){user(login:$login){contributionsCollection(from:$from,to:$to){\
contributionCalendar{weeks{contributionDays{date contributionCount}}}\
commitContributionsByRepository(maxRepositories:100){repository{nameWithOwner}contributions(first:100){pageInfo{hasNextPage}nodes{occurredAt commitCount}}}\
pullRequestContributionsByRepository(maxRepositories:100){repository{nameWithOwner}contributions(first:100){pageInfo{hasNextPage}nodes{occurredAt}}}\
issueContributionsByRepository(maxRepositories:100){repository{nameWithOwner}contributions(first:100){pageInfo{hasNextPage}nodes{occurredAt}}}\
pullRequestReviewContributionsByRepository(maxRepositories:100){repository{nameWithOwner}contributions(first:100){pageInfo{hasNextPage}nodes{occurredAt}}}\
repositoryContributions(first:100){pageInfo{hasNextPage}nodes{occurredAt repository{nameWithOwner}}}\
restrictedContributionsCount earliestRestrictedContributionDate latestRestrictedContributionDate\
}}}";

/// Something that answers GraphQL queries: `gh`, or fixtures in tests.
pub trait GraphQl {
    /// Fetches a public web page, for what the API doesn't expose. `None` when
    /// it can't; collection then goes on without it.
    fn fetch_page(&self, _url: &str) -> Option<String> {
        None
    }

    /// Runs `query` with string `variables` and returns the `data` object.
    ///
    /// # Errors
    ///
    /// When the query can't be sent or GitHub refuses it.
    fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error>;
}

/// The `data` of a GraphQL answer. An error that only says the user was not
/// found leaves the data to tell (a `null` user is a misspelled login, which
/// `collect` explains), and so does one about a repository of the languages
/// query that is gone or closed to you (`r0`, `r1`, ...); any other error
/// refuses the query.
fn data_of(value: &Value) -> Result<Value, Error> {
    if let Some(errors) = value.get("errors").filter(|e| !e.is_null()) {
        let not_found = errors.as_array().is_some_and(|list| {
            list.iter().all(|e| {
                let kind = e.get("type").and_then(Value::as_str);
                let path = e.pointer("/path/0").and_then(Value::as_str).unwrap_or("");
                let repo = path
                    .strip_prefix('r')
                    .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()));
                (kind == Some("NOT_FOUND") && e.get("path") == Some(&json!(["user"])))
                    || (repo && matches!(kind, Some("NOT_FOUND" | "FORBIDDEN")))
            })
        });
        if !not_found {
            return Err(Error::Collect(format!(
                "GitHub refused the query: {errors}"
            )));
        }
    }
    value
        .get("data")
        .filter(|d| !d.is_null())
        .cloned()
        .ok_or_else(|| Error::Collect("GitHub's answer had no data".into()))
}

/// GraphQL through the GitHub CLI, which brings its own authentication
/// locally and in Actions (`GH_TOKEN`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GhCli;

impl GraphQl for GhCli {
    fn fetch_page(&self, url: &str) -> Option<String> {
        let mut command = Command::new("curl");
        command.args(["-sfL", "--max-time", "20", "-A", "Mozilla/5.0 (gitbonsai)"]);
        // An achievement's detail is a fragment GitHub serves only to the
        // page that asks for it (406 otherwise).
        if url.ends_with("/detail") {
            command.args(["-H", "X-Requested-With: XMLHttpRequest"]);
        }
        let output = command.arg(url).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
        let mut last_error = String::new();
        // Two retries: GitHub occasionally answers a heavy query with a 502.
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            let mut command = Command::new("gh");
            command
                .args(["api", "graphql", "-f"])
                .arg(format!("query={query}"));
            for (name, value) in variables {
                command.arg("-f").arg(format!("{name}={value}"));
            }
            let output = command.output().map_err(|e| {
                Error::Collect(format!(
                    "can't run `gh` ({e}). Install the GitHub CLI from https://cli.github.com and run `gh auth login`"
                ))
            })?;
            let text = String::from_utf8_lossy(&output.stdout);
            if let Ok(value) = serde_json::from_str::<Value>(&text)
                && (output.status.success() || value.get("errors").is_some_and(|e| !e.is_null()))
            {
                return data_of(&value);
            }
            last_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        }
        Err(Error::Collect(format!(
            "`gh api graphql` failed: {last_error}. Check `gh auth status`, or set GH_TOKEN"
        )))
    }
}

/// Collects `login`'s history through `observed_on`, reporting progress.
/// With a usable `previous` snapshot ([`reusable`]) and not `full`, only the
/// days from the start of the previous calendar quarter are fetched again;
/// older days are kept as they were. Either way the dates `previous` knew
/// for achievement tiers are kept: GitHub shows only the first.
///
/// # Errors
///
/// When the user doesn't exist, a query fails, or GitHub's calendar stays
/// incomplete after a retry. No partial snapshot is returned.
pub fn collect(
    api: &dyn GraphQl,
    login: &str,
    observed_on: Date,
    previous: Option<&Snapshot>,
    full: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<Snapshot, Error> {
    let data = api.query(USER_QUERY, &[("login", login)])?;
    let user = data.get("user").filter(|u| !u.is_null()).ok_or_else(|| {
        Error::Collect(format!(
            "there is no GitHub user `{login}`; check the spelling"
        ))
    })?;
    let account_id = user
        .get("databaseId")
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Collect("GitHub didn't return the account id".into()))?;
    let login = user
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or(login)
        .to_string();
    let first_year = user
        .pointer("/contributionsCollection/contributionYears")
        .and_then(Value::as_array)
        .and_then(|years| years.iter().filter_map(Value::as_i64).min());

    let mut acc = Accumulator::default();
    let from = first_year
        .and_then(|y| i32::try_from(y).ok())
        .and_then(|y| Date::from_ymd(y, 1, 1))
        .unwrap_or(observed_on)
        .min(observed_on);
    // Reuse what an earlier run of this version collected, up to the
    // previous quarter.
    let cut = refetch_from(observed_on);
    let kept = previous.filter(|p| !full && reusable(p, account_id, from, cut));
    if let Some(p) = kept {
        progress(&format!(
            "reusing {} days before {cut}",
            p.days.iter().filter(|d| d.date < cut).count()
        ));
        acc.truncated = p
            .truncated_windows
            .iter()
            .filter(|w| w.to < cut)
            .copied()
            .collect();
    }
    let fetch_from = if kept.is_some() { cut.max(from) } else { from };
    if first_year.is_some() {
        let quarters = quarters(fetch_from, observed_on);
        let total = quarters.len();
        // A stable line for the gallery server's progress bar: done/total quarters.
        progress(&format!("progress 0/{total}"));
        for (i, window) in quarters.iter().enumerate() {
            progress(&format!(
                "{} .. {} ({}/{total})",
                window.from,
                window.to,
                i + 1,
            ));
            fetch_window(api, &login, *window, &mut acc)?;
            progress(&format!("progress {}/{total}", i + 1));
        }
        progress("languages");
        attribute(api, &mut acc)?;
    }

    // Fresh colors win; languages only in older days keep theirs.
    for (language, color) in kept.iter().flat_map(|p| &p.language_colors) {
        acc.colors.entry(language.clone()).or_insert(*color);
    }
    let older = kept
        .into_iter()
        .flat_map(|p| p.days.iter().filter(|d| d.date < cut).cloned());
    let fresh = acc
        .totals
        .iter()
        .filter(|(_, total)| **total > 0)
        .map(|(date, total)| Day {
            date: *date,
            total: *total,
            by_language: acc.by_language.remove(date).unwrap_or_default(),
            private: acc.private.get(date).copied().unwrap_or(0),
        });
    let days: Vec<Day> = older.chain(fresh).collect();
    let from = kept.map_or(from, |p| p.range.from.min(from));
    progress("archived repositories and achievements");
    let archived = archived(api, &login)?;
    let archived_dates = archived
        .iter()
        .filter_map(|(name, at)| Some((name.clone(), (*at)?)))
        .collect();
    let archived_repos = archived.into_iter().map(|(name, _)| name).collect();
    // An earlier run of this account dated the tiers it saw.
    let seen = previous.filter(|p| p.account_id == account_id);
    // A page GitHub won't serve right now (429, 5xx) keeps what the earlier
    // run saw, instead of clearing the eggs.
    let achievements = api
        .fetch_page(&format!("https://github.com/{login}?tab=achievements"))
        .map(|page| parse_achievements(&page, &login))
        .or_else(|| seen.map(|p| p.achievements.clone()))
        .unwrap_or_default();
    let achievement_dates = achievements
        .iter()
        .map(|(slug, &tier)| {
            let before = seen.and_then(|p| p.achievement_dates.get(slug));
            // The detail is fetched for a new tier, and for any tier above the
            // first: its history repairs a date an older run took as the day
            // it saw it.
            let detail = (before.map_or(0, Vec::len) < usize::from(tier) || tier > 1)
                .then(|| {
                    api.fetch_page(&format!(
                        "https://github.com/users/{login}/achievements/{slug}/detail"
                    ))
                })
                .flatten()
                .unwrap_or_default();
            let first = before
                .and_then(|b| b.first().copied())
                .or_else(|| parse_first_unlocked(&detail));
            let linked: Vec<Option<Date>> = parse_tier_links(&detail)
                .iter()
                .map(|link| link.as_deref().and_then(|l| reached_on(api, l)))
                .collect();
            let dates = tier_dates(tier, first, before.map(Vec::as_slice), &linked, observed_on);
            (slug.clone(), dates)
        })
        .filter(|(_, dates)| !dates.is_empty())
        .collect();
    let snapshot = Snapshot {
        schema: SCHEMA,
        login,
        account_id,
        range: DateRange {
            from,
            to: observed_on,
        },
        observed_on,
        collected_with: format!("gitbonsai {}", crate::VERSION),
        language_colors: acc.colors,
        days,
        truncated_windows: acc.truncated,
        achievements,
        archived_repos,
        achievement_dates,
        archived_dates,
        start: None,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

/// The first day collection fetches again when it reuses a snapshot: the
/// start of the calendar quarter before `observed_on`'s.
fn refetch_from(observed_on: Date) -> Date {
    let (year, month, _) = observed_on.ymd();
    let start = (month - 1) / 3 * 3 + 1;
    let (year, month) = if start == 1 {
        (year - 1, 10)
    } else {
        (year, start - 3)
    };
    Date::from_ymd(year, month, 1).unwrap_or(observed_on)
}

/// Whether `previous` can stand in for the days from `from` to before `cut`:
/// this schema, this account, collected by this gitbonsai version (a release
/// that changes collection always starts clean), starting no later than the
/// account's history does now, and reaching up to `cut`.
pub fn reusable(previous: &Snapshot, account_id: u64, from: Date, cut: Date) -> bool {
    previous.schema == SCHEMA
        && previous.account_id == account_id
        && previous.collected_with == format!("gitbonsai {}", crate::VERSION)
        && previous.range.from <= from
        && previous.observed_on >= cut.add_days(-1)
}

const ARCHIVED_QUERY: &str = "query($login:String!){user(login:$login){repositories(first:100,ownerAffiliations:OWNER,isArchived:true){nodes{name archivedAt}}}}";

/// The archived repositories `login` owns with the day each was archived,
/// oldest archive first (one kintsugi break each).
fn archived(api: &dyn GraphQl, login: &str) -> Result<Vec<(String, Option<Date>)>, Error> {
    let data = api.query(ARCHIVED_QUERY, &[("login", login)])?;
    let mut repos: Vec<(String, String)> = data
        .pointer("/user/repositories/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let name = n.get("name")?.as_str()?.to_string();
            let at = n
                .get("archivedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some((at, name))
        })
        .collect();
    repos.sort();
    Ok(repos
        .into_iter()
        .map(|(at, name)| (name, at.get(..10).and_then(|d| d.parse().ok())))
        .collect())
}

/// The day an achievement was first unlocked, from its detail fragment:
/// "First unlocked" for one with tiers, "Unlocked" for one without.
pub fn parse_first_unlocked(page: &str) -> Option<Date> {
    // "Unlocked" right before its date; HTML may break the line between.
    let rest = page.match_indices("nlocked").find_map(|(i, w)| {
        let after = &page[i + w.len()..];
        after
            .trim_start()
            .starts_with("<relative-time")
            .then_some(after)
    })?;
    let at = rest.find("datetime=\"")? + "datetime=\"".len();
    rest.get(at..at + 10)?.parse().ok()
}

/// Finds the pull request or discussion that reached each tier, tier 1 first,
/// in an achievement's detail fragment: its "History" lists one item per
/// tier. You get `None` for a tier GitHub shows as inaccessible (a private
/// repository) or that links a repository (Starstruck): neither has a date.
pub fn parse_tier_links(page: &str) -> Vec<Option<String>> {
    page.split("achievement-history-tier\"")
        .skip(1)
        .map(|item| {
            let body = item.split_once("TimelineItem-body")?.1;
            let body = body.split_once("</div>").map_or(body, |(b, _)| b);
            let href = body.split_once("href=\"/")?.1.split('"').next()?;
            (href.contains("/pull/") || href.contains("/discussions/")).then(|| href.to_string())
        })
        .collect()
}

/// Asks GitHub the day a tier's link was reached: the merge of
/// `owner/repo/pull/N`, or the accepted answer of `owner/repo/discussions/N`.
/// You get `None` for any other link, or when GitHub won't say.
fn reached_on(api: &dyn GraphQl, link: &str) -> Option<Date> {
    let mut parts = link.split(['/', '#']);
    let (owner, name, kind) = (parts.next()?, parts.next()?, parts.next()?);
    // A number, never text from the page, goes into the query itself.
    let number: u32 = parts.next()?.parse().ok()?;
    let (field, at) = match kind {
        "pull" => ("pullRequest", "mergedAt"),
        "discussions" => ("discussion", "answerChosenAt"),
        _ => return None,
    };
    let query = format!(
        "query($owner:String!,$name:String!){{repository(owner:$owner,name:$name){{{field}(number:{number}){{{at}}}}}}}"
    );
    let data = api
        .query(&query, &[("owner", owner), ("name", name)])
        .ok()?;
    data.pointer(&format!("/repository/{field}/{at}"))?
        .as_str()?
        .get(..10)?
        .parse()
        .ok()
}

/// Gives the day each tier up to `tier` was reached: tier 1 on `first` (or
/// as an earlier run recorded it), each higher tier on the earlier of the
/// day an earlier run recorded and the day its `linked` pull request or
/// answer reached it, else `observed_on`, the first run that saw it. A
/// recorded day can only be late (an older run used the day it saw the
/// tier), so a linked day repairs it. You get nothing without tier 1.
pub fn tier_dates(
    tier: u8,
    first: Option<Date>,
    previous: Option<&[Date]>,
    linked: &[Option<Date>],
    observed_on: Date,
) -> Vec<Date> {
    let previous = previous.unwrap_or(&[]);
    let Some(first) = first.or_else(|| previous.first().copied()) else {
        return Vec::new();
    };
    std::iter::once(first)
        .chain((1..usize::from(tier)).map(|i| {
            // The earliest known: a recorded date can only be late.
            let known = [previous.get(i).copied(), linked.get(i).copied().flatten()];
            known.into_iter().flatten().min().unwrap_or(observed_on)
        }))
        .collect()
}

/// Achievement tiers from the public achievements page: each card links to
/// `?achievement=<slug>`, with an `x2`..`x4` label for higher tiers. The page
/// lists every card twice; the first wins. A card ends at its `</a>`.
pub fn parse_achievements(page: &str, login: &str) -> BTreeMap<String, u8> {
    let marker = format!("href=\"/{login}?achievement=");
    let starts: Vec<usize> = page.match_indices(&marker).map(|(i, _)| i).collect();
    let mut found = BTreeMap::new();
    for (k, &start) in starts.iter().enumerate() {
        let rest = &page[start + marker.len()..];
        let Some(slug) = rest.split(['&', '"']).next().filter(|s| !s.is_empty()) else {
            continue;
        };
        // A card ends at its link's end; the last card has no next marker.
        let close = page[start..].find("</a>").map_or(page.len(), |i| start + i);
        let mut end = starts
            .get(k + 1)
            .copied()
            .unwrap_or(page.len())
            .min(close)
            .min(start + 4000);
        // A page is not ASCII: never cut a character in half.
        while !page.is_char_boundary(end) {
            end -= 1;
        }
        let card = &page[start..end];
        let tier = card
            .find("achievement-tier-label--")
            .and_then(|i| card[i..].find(">x").map(|j| i + j + 2))
            .and_then(|i| card[i..].chars().next())
            .and_then(|c| c.to_digit(10))
            .and_then(|d| u8::try_from(d).ok())
            .unwrap_or(1);
        found.entry(slug.to_string()).or_insert(tier);
    }
    found
}

#[derive(Default)]
struct Accumulator {
    totals: BTreeMap<Date, u32>,
    by_language: BTreeMap<Date, BTreeMap<String, u32>>,
    /// Contributions per repository (`owner/name`) and day, until
    /// [`attribute`] splits them over languages.
    by_repo: BTreeMap<String, BTreeMap<Date, u32>>,
    /// Each window's private count and the span GitHub gave it.
    restricted: Vec<(DateRange, u32, Option<(Date, Date)>)>,
    colors: BTreeMap<String, Option<Rgb>>,
    truncated: Vec<DateRange>,
    /// Private contributions per day, spread from each window's count.
    private: BTreeMap<Date, u32>,
}

/// Calendar quarters from `from` through `to`, clipped to the range.
///
/// # Panics
///
/// Never: every quarter starts on the first of a month that exists.
pub fn quarters(from: Date, to: Date) -> Vec<DateRange> {
    let mut out = Vec::new();
    let (mut year, month, _) = from.ymd();
    let mut quarter_start = (month - 1) / 3 * 3 + 1;
    loop {
        let start = Date::from_ymd(year, quarter_start, 1).expect("a quarter starts on a real day");
        let (next_year, next_month) = if quarter_start == 10 {
            (year + 1, 1)
        } else {
            (year, quarter_start + 3)
        };
        let end = Date::from_ymd(next_year, next_month, 1)
            .expect("a quarter starts on a real day")
            .add_days(-1);
        if start > to {
            break;
        }
        out.push(DateRange {
            from: start.max(from),
            to: end.min(to),
        });
        year = next_year;
        quarter_start = next_month;
    }
    out
}

/// Fetches `window` as two halves.
fn split_window(
    api: &dyn GraphQl,
    login: &str,
    window: DateRange,
    acc: &mut Accumulator,
) -> Result<(), Error> {
    let mid = window.from.add_days(window.len_days() / 2 - 1);
    let first = DateRange {
        from: window.from,
        to: mid,
    };
    fetch_window(api, login, first, acc)?;
    let second = DateRange {
        from: mid.add_days(1),
        to: window.to,
    };
    fetch_window(api, login, second, acc)
}

fn fetch_window(
    api: &dyn GraphQl,
    login: &str,
    window: DateRange,
    acc: &mut Accumulator,
) -> Result<(), Error> {
    let from = format!("{}T00:00:00Z", window.from);
    let to = format!("{}T23:59:59Z", window.to);
    let days = usize::try_from(window.len_days()).unwrap_or(0);
    // Asked twice at most: GitHub sometimes leaves out days (git-koi 1.0.2:
    // across February 29), and a second answer usually has them all.
    let mut attempt = 0;
    let (data, calendar) = loop {
        let data = match api.query(
            WINDOW_QUERY,
            &[("login", login), ("from", &from), ("to", &to)],
        ) {
            // A busy window can be too heavy for GitHub in one query: it says
            // so, or its gateway gives up (after the retries in `query`).
            Err(Error::Collect(why))
                if ["RESOURCE_LIMITS_EXCEEDED", "HTTP 502", "HTTP 504"]
                    .iter()
                    .any(|e| why.contains(e))
                    && window.from < window.to =>
            {
                return split_window(api, login, window, acc);
            }
            answer => answer?,
        };
        let calendar = calendar_days(&data, window);
        if calendar.len() == days {
            break (data, calendar);
        }
        attempt += 1;
        if attempt == 2 {
            return Err(Error::Collect(format!(
                "GitHub returned {} of {} calendar days for {} .. {}; try again later",
                calendar.len(),
                window.len_days(),
                window.from,
                window.to
            )));
        }
    };

    let collection = data
        .pointer("/user/contributionsCollection")
        .cloned()
        .unwrap_or(Value::Null);
    let commits = collection
        .get("commitContributionsByRepository")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let list = |name: &str| {
        collection
            .get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let prs = list("pullRequestContributionsByRepository");
    let issues = list("issueContributionsByRepository");
    let reviews = list("pullRequestReviewContributionsByRepository");
    // Created repositories, reshaped like the lists above: one entry per
    // repository creation.
    let created: Vec<Value> = collection
        .pointer("/repositoryContributions/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|n| {
            json!({
                "repository": n.get("repository").cloned().unwrap_or(Value::Null),
                "contributions": {"nodes": [{"occurredAt": n.get("occurredAt").cloned().unwrap_or(Value::Null)}]}
            })
        })
        .collect();
    let more_created = collection
        .pointer("/repositoryContributions/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cut_off = |repos: &[Value]| {
        repos.len() >= MAX_REPOSITORIES
            || repos.iter().any(|r| {
                r.pointer("/contributions/pageInfo/hasNextPage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
    };

    if cut_off(&commits) || cut_off(&prs) || cut_off(&issues) || cut_off(&reviews) || more_created {
        if window.from < window.to {
            return split_window(api, login, window, acc);
        }
        acc.truncated.push(window);
    }

    for (date, count) in calendar {
        acc.totals.insert(date, count);
    }
    // Commits count their commits; every other kind counts one.
    for (repos, counted) in [
        (&commits, true),
        (&prs, false),
        (&issues, false),
        (&reviews, false),
        (&created, false),
    ] {
        for repo in repos {
            let Some(name) = repo
                .pointer("/repository/nameWithOwner")
                .and_then(Value::as_str)
            else {
                continue;
            };
            let nodes = repo
                .pointer("/contributions/nodes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for node in nodes {
                let Some(date) = node
                    .get("occurredAt")
                    .and_then(Value::as_str)
                    .and_then(|s| s.get(..10))
                    .and_then(|s| s.parse::<Date>().ok())
                else {
                    continue;
                };
                if !window.contains(date) {
                    continue;
                }
                let n = if counted {
                    node.get("commitCount")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(0)
                } else {
                    1
                };
                *acc.by_repo
                    .entry(name.to_string())
                    .or_default()
                    .entry(date)
                    .or_default() += n;
            }
        }
    }
    let count = collection
        .get("restrictedContributionsCount")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if count > 0 {
        let day_of = |name: &str| {
            collection
                .get(name)
                .and_then(Value::as_str)
                .and_then(|s| s.get(..10))
                .and_then(|s| s.parse::<Date>().ok())
        };
        let span = day_of("earliestRestrictedContributionDate")
            .zip(day_of("latestRestrictedContributionDate"));
        acc.restricted.push((window, count, span));
    }
    Ok(())
}

/// The most repositories one languages query asks about.
const LANGUAGE_BATCH: usize = 50;

/// Splits every repository's contributions over its languages, then spreads
/// each window's private count over what the languages leave.
///
/// Languages come from one query per 50 repositories, after all windows,
/// instead of inside every window's query: that keeps the API load of a run
/// to about one extra call. A repository's work goes to all its languages
/// at their share of its code, so the tree shows what the repositories are
/// written in, not which lines you wrote.
fn attribute(api: &dyn GraphQl, acc: &mut Accumulator) -> Result<(), Error> {
    let names: Vec<String> = acc.by_repo.keys().cloned().collect();
    for chunk in names.chunks(LANGUAGE_BATCH) {
        let mut params = Vec::new();
        let mut fields = Vec::new();
        let mut variables: Vec<(String, String)> = Vec::new();
        for (i, name) in chunk.iter().enumerate() {
            let Some((owner, repo)) = name.split_once('/') else {
                continue;
            };
            params.push(format!("$o{i}:String!,$n{i}:String!"));
            fields.push(format!(
                "r{i}:repository(owner:$o{i},name:$n{i}){{languages(first:100,orderBy:{{field:SIZE,direction:DESC}}){{edges{{size node{{name color}}}}}}}}"
            ));
            variables.push((format!("o{i}"), owner.to_string()));
            variables.push((format!("n{i}"), repo.to_string()));
        }
        if params.is_empty() {
            continue;
        }
        let query = format!("query({}){{{}}}", params.join(","), fields.join(" "));
        let refs: Vec<(&str, &str)> = variables
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let data = api.query(&query, &refs)?;
        for (i, name) in chunk.iter().enumerate() {
            let languages = languages_of(data.get(format!("r{i}")).unwrap_or(&Value::Null));
            let Some(days) = acc.by_repo.get(name).filter(|_| !languages.is_empty()) else {
                continue;
            };
            for (language, _, color) in &languages {
                acc.colors.entry(language.clone()).or_insert(*color);
            }
            let sizes: Vec<u64> = languages.iter().map(|l| l.1).collect();
            let mut carry = vec![0; sizes.len()];
            for (date, &n) in days {
                let day = acc.by_language.entry(*date).or_default();
                for (i, k) in hand_out(&mut carry, &sizes, n).into_iter().enumerate() {
                    if k > 0 {
                        *day.entry(languages[i].0.clone()).or_default() += k;
                    }
                }
            }
        }
    }
    // GitHub gives a window's private count, not its days: spread it over
    // the days the languages leave something on.
    for (window, count, span) in std::mem::take(&mut acc.restricted) {
        let leftover: BTreeMap<Date, u32> = acc
            .totals
            .range(window.from..=window.to)
            .map(|(day, total)| {
                let named: u32 = acc.by_language.get(day).map_or(0, |l| l.values().sum());
                (*day, total.saturating_sub(named))
            })
            .collect();
        acc.private.extend(spread_private(&leftover, count, span));
    }
    Ok(())
}

/// Reads a repository's languages, largest first (by name on a tie): name,
/// size in bytes and color. You get an empty list for a repository that is
/// gone or that GitHub knows no language of; its work then counts as
/// private.
fn languages_of(repo: &Value) -> Vec<(String, u64, Option<Rgb>)> {
    let edges = repo.pointer("/languages/edges").and_then(Value::as_array);
    let mut out: Vec<(String, u64, Option<Rgb>)> = edges
        .into_iter()
        .flatten()
        .filter_map(|edge| {
            let name = edge.pointer("/node/name").and_then(Value::as_str)?;
            let color = edge
                .pointer("/node/color")
                .and_then(Value::as_str)
                .and_then(|c| c.parse::<Rgb>().ok());
            let size = edge.get("size").and_then(Value::as_u64).unwrap_or(0);
            Some((name.to_string(), size, color))
        })
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // Languages GitHub sized at nothing share the work equally.
    if out.iter().all(|l| l.1 == 0) {
        for l in &mut out {
            l.1 = 1;
        }
    }
    out
}

/// Splits `n` contributions over languages of `sizes`: each gets its share of
/// `n` added to its `carry`, then every whole one goes to the largest carry
/// (the larger language on a tie). The parts always sum to `n`, and a carry
/// kept over a repository's days lets a small language take a turn on days
/// of one commit, which rounding each day on its own would never give it.
fn hand_out(carry: &mut [i128], sizes: &[u64], n: u32) -> Vec<u32> {
    let total: i128 = sizes.iter().map(|&s| i128::from(s)).sum();
    for (c, &s) in carry.iter_mut().zip(sizes) {
        *c += i128::from(n) * i128::from(s);
    }
    let mut parts = vec![0; sizes.len()];
    for _ in 0..n {
        let Some(i) = (0..carry.len()).reduce(|a, b| if carry[b] > carry[a] { b } else { a })
        else {
            break;
        };
        carry[i] -= total;
        parts[i] += 1;
    }
    parts
}

/// `count` private contributions over the days of `leftover` (what the
/// languages leave each day), only days inside `span` when given: in
/// proportion to the leftover, never above it, rounded by largest remainder
/// (the earlier day on a tie) so the days sum to `count`, or to all the
/// leftover when GitHub counted more.
fn spread_private(
    leftover: &BTreeMap<Date, u32>,
    count: u32,
    span: Option<(Date, Date)>,
) -> BTreeMap<Date, u32> {
    let days: Vec<(Date, u32)> = leftover
        .iter()
        .filter(|(day, left)| **left > 0 && span.is_none_or(|(a, z)| a <= **day && **day <= z))
        .map(|(day, left)| (*day, *left))
        .collect();
    let room: u64 = days.iter().map(|(_, left)| u64::from(*left)).sum();
    let n = u64::from(count).min(room);
    if n == 0 {
        return BTreeMap::new();
    }
    // Integer shares: floor(n * left / room), remainders ranked.
    let mut out: Vec<(Date, u64, u64)> = days
        .iter()
        .map(|(day, left)| {
            let exact = n * u64::from(*left);
            (*day, exact / room, exact % room)
        })
        .collect();
    let given: u64 = out.iter().map(|o| o.1).sum();
    let mut order: Vec<usize> = (0..out.len()).collect();
    order.sort_by(|&a, &b| out[b].2.cmp(&out[a].2).then(out[a].0.cmp(&out[b].0)));
    for &i in order.iter().take(usize::try_from(n - given).unwrap_or(0)) {
        out[i].1 += 1;
    }
    out.into_iter()
        .filter(|o| o.1 > 0)
        .map(|(day, k, _)| (day, u32::try_from(k).unwrap_or(u32::MAX)))
        .collect()
}

fn calendar_days(data: &Value, window: DateRange) -> BTreeMap<Date, u32> {
    let mut days = BTreeMap::new();
    let weeks = data
        .pointer("/user/contributionsCollection/contributionCalendar/weeks")
        .and_then(Value::as_array);
    for week in weeks.into_iter().flatten() {
        let Some(list) = week.get("contributionDays").and_then(Value::as_array) else {
            continue;
        };
        for day in list {
            let date = day
                .get("date")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Date>().ok());
            let count = day
                .get("contributionCount")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            if let (Some(date), Some(count)) = (date, count)
                && window.contains(date)
            {
                days.insert(date, count);
            }
        }
    }
    days
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    /// Answers with a calendar of one contribution a day, and one Rust commit
    /// per day; reports `cut` when the window is longer than `split_above` days.
    struct Fake {
        split_above: i32,
        calls: RefCell<usize>,
    }

    impl GraphQl for Fake {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            *self.calls.borrow_mut() += 1;
            if query.starts_with("query($login:String!){") {
                return Ok(
                    json!({"user": {"login": "octo", "databaseId": 42, "contributionsCollection": {"contributionYears": [2026]}}}),
                );
            }
            if query.contains("repository(owner:") {
                return Ok(languages_answer(variables));
            }
            let get = |name: &str| {
                variables
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| *v)
                    .unwrap()
            };
            let from: Date = get("from")[..10].parse().unwrap();
            let to: Date = get("to")[..10].parse().unwrap();
            let span = to.days_since(from) + 1;
            let days: Vec<Value> = (0..span)
                .map(|i| json!({"date": from.add_days(i).to_string(), "contributionCount": 1}))
                .collect();
            let nodes: Vec<Value> = (0..span)
                .map(|i| json!({"occurredAt": format!("{}T12:00:00Z", from.add_days(i)), "commitCount": 1}))
                .collect();
            Ok(json!({"user": {"contributionsCollection": {
                "contributionCalendar": {"weeks": [{"contributionDays": days}]},
                "commitContributionsByRepository": [{
                    "repository": {"nameWithOwner": "octo/Rust"},
                    "contributions": {"pageInfo": {"hasNextPage": span > self.split_above}, "nodes": nodes}
                }],
                "pullRequestContributionsByRepository": []
            }}}))
        }
    }

    /// Answers every window query with `answer(from, to)` as the
    /// contributions collection, counting calls.
    struct Scripted<F: Fn(Date, Date) -> Value> {
        answer: F,
        calls: RefCell<usize>,
    }

    impl<F: Fn(Date, Date) -> Value> GraphQl for Scripted<F> {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            *self.calls.borrow_mut() += 1;
            if query.contains("repository(owner:") {
                return Ok(languages_answer(variables));
            }
            let get = |name: &str| variables.iter().find(|(n, _)| *n == name).unwrap().1;
            let from: Date = get("from")[..10].parse().unwrap();
            let to: Date = get("to")[..10].parse().unwrap();
            Ok(json!({"user": {"contributionsCollection": (self.answer)(from, to)}}))
        }
    }

    /// Answers the languages query: `octo/mixed` is 70% Rust, 19% TypeScript
    /// and 11% Python, `octo/bare` has no language, `octo/gone` is not
    /// there, and any other `octo/<L>` is all `<L>`.
    fn languages_answer(variables: &[(&str, &str)]) -> Value {
        let mut data = serde_json::Map::new();
        for (key, name) in variables {
            let Some(i) = key.strip_prefix('n') else {
                continue;
            };
            let edges = match *name {
                "mixed" => json!([
                    {"size": 70, "node": {"name": "Rust", "color": "#dea584"}},
                    {"size": 19, "node": {"name": "TypeScript", "color": null}},
                    {"size": 11, "node": {"name": "Python", "color": null}}
                ]),
                "bare" => json!([]),
                "gone" => {
                    data.insert(format!("r{i}"), Value::Null);
                    continue;
                }
                n => json!([{"size": 88, "node": {"name": n, "color": null}}]),
            };
            data.insert(format!("r{i}"), json!({"languages": {"edges": edges}}));
        }
        Value::Object(data)
    }

    fn calendar(from: Date, to: Date, count: u32) -> Value {
        let days: Vec<Value> = (0..=to.days_since(from))
            .map(|i| json!({"date": from.add_days(i).to_string(), "contributionCount": count}))
            .collect();
        json!({"weeks": [{"contributionDays": days}]})
    }

    fn repo(language: &str, more: bool, days: &[Date]) -> Value {
        let nodes: Vec<Value> = days
            .iter()
            .map(|d| json!({"occurredAt": format!("{d}T12:00:00Z"), "commitCount": 1}))
            .collect();
        json!({
            "repository": {"nameWithOwner": format!("octo/{language}")},
            "contributions": {"pageInfo": {"hasNextPage": more}, "nodes": nodes}
        })
    }

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }

    #[test]
    fn issues_reviews_and_new_repos_grow_their_language() {
        let day = d("2026-10-05");
        let api = Scripted {
            answer: |from, to| {
                json!({
                    "contributionCalendar": calendar(from, to, 3),
                    "commitContributionsByRepository": [],
                    "pullRequestContributionsByRepository": [],
                    "issueContributionsByRepository": [repo("Go", false, &[day])],
                    "pullRequestReviewContributionsByRepository": [repo("Go", false, &[day])],
                    "repositoryContributions": {"pageInfo": {"hasNextPage": false}, "nodes": [
                        {"occurredAt": format!("{day}T09:00:00Z"), "repository": {"nameWithOwner": "octo/Rust"}}
                    ]},
                    "restrictedContributionsCount": 0
                })
            },
            calls: RefCell::new(0),
        };
        let mut acc = Accumulator::default();
        fetch_window(&api, "octo", DateRange { from: day, to: day }, &mut acc).unwrap();
        attribute(&api, &mut acc).unwrap();
        let langs = &acc.by_language[&day];
        assert_eq!((langs["Go"], langs["Rust"]), (2, 1), "{langs:?}");
        assert_eq!(acc.private.get(&day).copied().unwrap_or(0), 0);
    }

    #[test]
    fn a_repos_work_is_split_over_its_languages() {
        let from = d("2026-10-01");
        let days: Vec<Date> = (0..88).map(|i| from.add_days(i)).collect();
        let to = days[87];
        let api = Scripted {
            answer: |from, to| {
                json!({
                    "contributionCalendar": calendar(from, to, 1),
                    "commitContributionsByRepository": [repo("mixed", false, &days)],
                    "pullRequestContributionsByRepository": [],
                    "restrictedContributionsCount": 0
                })
            },
            calls: RefCell::new(0),
        };
        let mut acc = Accumulator::default();
        fetch_window(&api, "octo", DateRange { from, to }, &mut acc).unwrap();
        attribute(&api, &mut acc).unwrap();
        let mut sum: BTreeMap<&str, u32> = BTreeMap::new();
        for langs in acc.by_language.values() {
            assert_eq!(langs.values().sum::<u32>(), 1, "one commit a day stays one");
            for (name, n) in langs {
                *sum.entry(name.as_str()).or_default() += n;
            }
        }
        assert_eq!(
            (sum["Rust"], sum["TypeScript"], sum["Python"]),
            (61, 17, 10),
            "61.6, 16.7 and 9.7, each within one: {sum:?}"
        );
        assert!(acc.private.is_empty());
    }

    #[test]
    fn work_in_a_repo_without_languages_counts_as_private() {
        let day = d("2026-10-05");
        let api = Scripted {
            answer: |from, to| {
                json!({
                    "contributionCalendar": calendar(from, to, 3),
                    "commitContributionsByRepository": [
                        repo("bare", false, &[day]),
                        repo("gone", false, &[day]),
                        repo("Go", false, &[day])
                    ],
                    "pullRequestContributionsByRepository": [],
                    "restrictedContributionsCount": 19
                })
            },
            calls: RefCell::new(0),
        };
        let mut acc = Accumulator::default();
        fetch_window(&api, "octo", DateRange { from: day, to: day }, &mut acc).unwrap();
        attribute(&api, &mut acc).unwrap();
        assert_eq!(acc.by_language[&day], [("Go".to_string(), 1)].into());
        assert_eq!(acc.private[&day], 2, "the leftover caps the private count");
        assert_eq!(*api.calls.borrow(), 2, "one window, one languages query");
    }

    #[test]
    fn a_repo_gone_from_the_languages_query_is_no_error() {
        let gone = |kind: &str, path: Value| {
            data_of(&json!({"data": {"r3": null}, "errors": [{"type": kind, "path": path}]}))
        };
        assert!(gone("NOT_FOUND", json!(["r3"])).is_ok());
        assert!(gone("FORBIDDEN", json!(["r3"])).is_ok());
        assert!(gone("FORBIDDEN", json!(["user"])).is_err());
        assert!(gone("NOT_FOUND", json!(["rx"])).is_err());
    }

    #[test]
    fn hand_out_gives_every_contribution_to_one_language() {
        let mut carry = vec![0; 3];
        assert_eq!(
            hand_out(&mut carry, &[3, 19, 88], 88),
            [3, 15, 70],
            "2.4, 15.2 and 70.4"
        );
        assert_eq!(hand_out(&mut [0, 0], &[0, 0], 3).iter().sum::<u32>(), 3);
    }

    #[test]
    fn a_cut_off_review_list_splits_the_window() {
        let (a, b) = (d("2026-10-05"), d("2026-10-06"));
        let api = Scripted {
            answer: |from: Date, to: Date| {
                json!({
                    "contributionCalendar": calendar(from, to, 1),
                    "commitContributionsByRepository": [],
                    "pullRequestContributionsByRepository": [],
                    "issueContributionsByRepository": [],
                    "pullRequestReviewContributionsByRepository": [repo("Go", to > from, &[from])],
                    "restrictedContributionsCount": 0
                })
            },
            calls: RefCell::new(0),
        };
        let mut acc = Accumulator::default();
        fetch_window(&api, "octo", DateRange { from: a, to: b }, &mut acc).unwrap();
        assert_eq!(*api.calls.borrow(), 3, "the window and its two halves");
        attribute(&api, &mut acc).unwrap();
        assert_eq!(acc.by_language[&b]["Go"], 1);
    }

    #[test]
    fn a_windows_private_count_lands_on_its_days() {
        let day = d("2026-10-05");
        let api = Scripted {
            answer: |from, to| {
                json!({
                    "contributionCalendar": calendar(from, to, 3),
                    "commitContributionsByRepository": [repo("Rust", false, &[day])],
                    "pullRequestContributionsByRepository": [],
                    "restrictedContributionsCount": 2,
                    "earliestRestrictedContributionDate": "2026-10-05",
                    "latestRestrictedContributionDate": "2026-10-05"
                })
            },
            calls: RefCell::new(0),
        };
        let mut acc = Accumulator::default();
        fetch_window(&api, "octo", DateRange { from: day, to: day }, &mut acc).unwrap();
        attribute(&api, &mut acc).unwrap();
        assert_eq!(acc.private[&day], 2);
    }

    fn spread(leftover: &[(Date, u32)], count: u32, span: Option<(Date, Date)>) -> Vec<u32> {
        let map: BTreeMap<Date, u32> = leftover.iter().copied().collect();
        let out = spread_private(&map, count, span);
        leftover
            .iter()
            .map(|(d, _)| out.get(d).copied().unwrap_or(0))
            .collect()
    }

    #[test]
    fn private_is_spread_by_leftover() {
        let (a, b) = (d("2026-10-05"), d("2026-10-06"));
        assert_eq!(
            spread(&[(a, 3), (b, 1)], 2, None),
            [2, 0],
            "1.5 and 0.5: the earlier wins"
        );
        assert_eq!(spread(&[(a, 3), (b, 1)], 4, None), [3, 1]);
        assert_eq!(spread(&[(a, 2), (b, 2)], 3, None).iter().sum::<u32>(), 3);
    }

    #[test]
    fn private_never_exceeds_the_leftover() {
        let a = d("2026-10-05");
        assert_eq!(spread(&[(a, 1)], 5, None), [1]);
        assert_eq!(spread(&[(a, 0)], 5, None), [0]);
    }

    #[test]
    fn private_stays_inside_its_dates() {
        let (a, b) = (d("2026-10-05"), d("2026-10-06"));
        assert_eq!(spread(&[(a, 3), (b, 3)], 2, Some((b, b))), [0, 2]);
    }

    /// GitHub's answer for a login that does not exist.
    fn nobody() -> Value {
        json!({"data": {"user": null}, "errors": [{"type": "NOT_FOUND", "path": ["user"],
            "message": "Could not resolve to a User with the login of 'octo-typo'."}]})
    }

    #[test]
    fn a_misspelled_login_gets_the_friendly_message() {
        struct Nobody;
        impl GraphQl for Nobody {
            fn query(&self, _: &str, _: &[(&str, &str)]) -> Result<Value, Error> {
                data_of(&nobody())
            }
        }
        let err = collect(
            &Nobody,
            "octo-typo",
            d("2026-11-15"),
            None,
            false,
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("there is no GitHub user `octo-typo`"), "{err}");
    }

    #[test]
    fn only_not_found_errors_leave_the_data_to_tell() {
        assert_eq!(data_of(&nobody()).unwrap(), json!({"user": null}));
        let refused =
            json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "slow down"}]});
        assert!(data_of(&refused).is_err());
        assert_eq!(
            data_of(&json!({"data": {"x": 1}})).unwrap(),
            json!({"x": 1})
        );
        assert!(data_of(&json!({})).is_err(), "no data at all");
        // Only a missing user is left to the data; anything else missing
        // refuses, so nothing is skipped silently.
        let nested = json!({"data": {"user": {}}, "errors": [{"type": "NOT_FOUND",
            "path": ["user", "contributionsCollection", "repositoryContributions"]}]});
        assert!(data_of(&nested).is_err());
    }

    #[test]
    fn achievement_tiers_are_read_from_the_page() {
        let page = concat!(
            r#"<a href="/octo?achievement=pull-shark&amp;tab=achievements"><img alt="Achievement: Pull Shark">"#,
            r#"<span class="achievement-tier-label achievement-tier-label--silver">x3</span></a>"#,
            r#"<a href="/octo?achievement=public-sponsor&amp;tab=achievements"><img alt="Achievement: Public Sponsor"></a>"#,
            r#"<a href="/octo?achievement=pull-shark&amp;tab=achievements"><span class="achievement-tier-label--bronze">x2</span></a>"#,
        );
        let found = parse_achievements(page, "octo");
        assert_eq!(found["pull-shark"], 3);
        assert_eq!(found["public-sponsor"], 1);
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn the_detail_names_the_first_unlock() {
        let page = r#"<span > Bronze and Silver unlocked </span> &middot; First unlocked <relative-time datetime="2024-12-13T20:51:00Z" month="short">"#;
        assert_eq!(
            parse_first_unlocked(page),
            Some("2024-12-13".parse().unwrap())
        );
        assert_eq!(parse_first_unlocked("<div>nothing</div>"), None);
        // An achievement without tiers says "Unlocked".
        let single = "<span> 100% unlocked </span> &middot; Unlocked
      <relative-time datetime=\"2025-12-17T05:14:29Z\">";
        assert_eq!(
            parse_first_unlocked(single),
            Some("2025-12-17".parse().unwrap())
        );
    }

    #[test]
    fn higher_tiers_are_dated_by_the_run_that_first_saw_them() {
        let d = |s: &str| -> Date { s.parse().unwrap() };
        let today = d("2026-11-16");
        let first = Some(d("2024-12-13"));
        assert_eq!(tier_dates(1, first, None, &[], today), [d("2024-12-13")]);
        assert_eq!(
            tier_dates(3, first, None, &[], today),
            [d("2024-12-13"), today, today],
            "seen for the first time today"
        );
        let before = [d("2024-12-13"), d("2025-06-01")];
        assert_eq!(
            tier_dates(3, first, Some(&before), &[], today),
            [d("2024-12-13"), d("2025-06-01"), today],
            "an earlier run's dates are kept"
        );
        assert_eq!(tier_dates(2, None, Some(&before), &[], today), before);
        assert_eq!(tier_dates(2, None, None, &[], today), [], "undated");
        let linked = [None, None, Some(d("2025-03-19"))];
        assert_eq!(
            tier_dates(3, first, Some(&before), &linked, today),
            [d("2024-12-13"), d("2025-06-01"), d("2025-03-19")],
            "a linked merge dates a new tier"
        );
        // A run before history links were read dated a tier on the day it
        // saw it, always on or after the real day: a linked date repairs it.
        let seen_late = [d("2024-12-13"), d("2026-11-17")];
        let linked = [None, Some(d("2025-03-19"))];
        assert_eq!(
            tier_dates(2, first, Some(&seen_late), &linked, today),
            [d("2024-12-13"), d("2025-03-19")],
            "an earlier linked date replaces a recorded one"
        );
    }

    /// A detail fragment's history as GitHub serves it: one item per tier.
    const HISTORY: &str = r#"<div class="TimelineItem TimelineItem--condensed achievement-history-tier">
<div class="TimelineItem-badge"><svg class="octicon"><path d="M8 4"></path></svg></div>
<div class="TimelineItem-body text-small"><span class="color-fg-muted">inaccessible</span> &middot; <span>2nd pull request merged</span></div>
</div>
<div class="TimelineItem TimelineItem--condensed achievement-history-tier">
<div class="TimelineItem-badge"><svg class="octicon"><path d="M8 4"></path></svg></div>
<div class="TimelineItem-body text-small"><a class="Link" href="/vincent/vega/pull/319">vincent/vega#319</a> &middot; <span>16th pull request merged</span></div>
</div>
<div class="TimelineItem TimelineItem--condensed achievement-history-tier">
<div class="TimelineItem-badge"><svg class="octicon"><path d="M8 4"></path></svg></div>
<div class="TimelineItem-body text-small"><a class="Link" href="/jules/pulp/discussions/88#discussioncomment-1988">jules/pulp#88</a> &middot; <span>8th accepted answer</span></div>
</div>
<div class="TimelineItem TimelineItem--condensed achievement-history-tier">
<div class="TimelineItem-badge"><svg class="octicon"><path d="M8 4"></path></svg></div>
<div class="TimelineItem-body text-small"><a class="Link" href="/mia/wallace">mia/wallace</a> &middot; <span>16 stars</span></div>
</div>
</div></div>"#;

    #[test]
    fn the_history_links_what_reached_each_tier() {
        assert_eq!(
            parse_tier_links(HISTORY),
            [
                None,
                Some("vincent/vega/pull/319".to_string()),
                Some("jules/pulp/discussions/88#discussioncomment-1988".to_string()),
                None,
            ]
        );
        assert_eq!(
            parse_tier_links("<div>nothing</div>"),
            [] as [Option<String>; 0]
        );
    }

    /// Answers a tier's pull request or discussion query with one date each.
    struct Merges;

    impl GraphQl for Merges {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            assert_eq!(variables[1].0, "name", "{variables:?}");
            Ok(if query.contains("pullRequest(number:319){mergedAt}") {
                json!({"repository": {"pullRequest": {"mergedAt": "2019-03-19T08:08:08Z"}}})
            } else if query.contains("discussion(number:88){answerChosenAt}") {
                json!({"repository": {"discussion": {"answerChosenAt": "2025-08-03T19:19:00Z"}}})
            } else {
                json!({"repository": null})
            })
        }
    }

    #[test]
    fn a_linked_tier_is_dated_by_its_merge_or_accepted_answer() {
        assert_eq!(
            reached_on(&Merges, "vincent/vega/pull/319"),
            Some(d("2019-03-19"))
        );
        assert_eq!(
            reached_on(&Merges, "jules/pulp/discussions/88#discussioncomment-1988"),
            Some(d("2025-08-03"))
        );
        assert_eq!(reached_on(&Merges, "vincent/vega/pull/3"), None, "unknown");
        assert_eq!(reached_on(&Merges, "mia/wallace"), None, "a repository");
        assert_eq!(
            reached_on(&Merges, "mia/wallace/pull/1){x}"),
            None,
            "no number"
        );
    }

    #[test]
    fn the_last_card_ends_at_its_link() {
        let card = |slug: &str, label: &str| {
            format!(r#"<a href="/octo?achievement={slug}&amp;tab=achievements">{label}</a>"#)
        };
        let page = format!(
            "{}{}<div><span class=\"achievement-tier-label--gold\">x3</span></div>",
            card(
                "starstruck",
                r#"<span class="achievement-tier-label--gold">x2</span>"#
            ),
            card("quickdraw", "")
        );
        let found = parse_achievements(&page, "octo");
        assert_eq!(found["starstruck"], 2);
        assert_eq!(
            found["quickdraw"], 1,
            "the label after the link is not its own"
        );
    }

    #[test]
    fn achievements_survive_a_cut_inside_a_character() {
        let head = r#"<a href="/octo?achievement=starstruck&amp;tab=achievements">"#;
        // Pad so byte 4000 after the card's start (after `<a `) falls inside
        // an e-acute.
        let pad = "a".repeat(3 + 3999 - head.len());
        let page = format!(
            "{head}{pad}\u{e9}\u{e9}<span class=\"achievement-tier-label--gold\">x4</span></a>"
        );
        assert!(
            !page.is_char_boundary(3 + 4000),
            "the cut lands inside a character"
        );
        let found = parse_achievements(&page, "octo");
        assert_eq!(found["starstruck"], 1, "the tier label lies past the cut");
    }

    #[test]
    fn quarters_cover_the_range_without_gaps() {
        let q = quarters("2025-02-10".parse().unwrap(), "2026-01-05".parse().unwrap());
        assert_eq!(q.first().unwrap().from.to_string(), "2025-02-10");
        assert_eq!(q.last().unwrap().to.to_string(), "2026-01-05");
        for pair in q.windows(2) {
            assert_eq!(pair[0].to.add_days(1), pair[1].from);
        }
        assert!(q.iter().all(|w| w.len_days() <= 92));
    }

    /// The server reads `progress <done>/<total>`: 0 once the quarters are
    /// known, then one line after each quarter is fetched.
    #[test]
    fn progress_counts_the_quarters_fetched() {
        let fake = Fake {
            split_above: 400,
            calls: RefCell::new(0),
        };
        let mut lines = Vec::new();
        let observed: Date = "2026-09-30".parse().unwrap();
        collect(&fake, "octo", observed, None, false, &mut |l| {
            if l.starts_with("progress ") {
                lines.push(l.to_string());
            }
        })
        .unwrap();
        // 2026's first three quarters.
        assert_eq!(
            lines,
            [
                "progress 0/3",
                "progress 1/3",
                "progress 2/3",
                "progress 3/3"
            ]
        );
    }

    #[test]
    fn cut_off_windows_split_until_they_fit() {
        let fake = Fake {
            split_above: 20,
            calls: RefCell::new(0),
        };
        let observed: Date = "2026-03-31".parse().unwrap();
        let snapshot = collect(&fake, "octo", observed, None, false, &mut |_| {}).unwrap();
        assert_eq!(snapshot.account_id, 42);
        assert_eq!(snapshot.days.len(), 90);
        assert!(
            snapshot
                .days
                .iter()
                .all(|d| d.total == 1 && d.by_language["Rust"] == 1)
        );
        assert_eq!(snapshot.truncated_windows, []);
        assert!(*fake.calls.borrow() > 2, "the quarter was split");
    }

    /// Refuses windows longer than 20 days as too heavy, as GitHub does for a
    /// busy quarter.
    struct Heavy(Fake);

    impl GraphQl for Heavy {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            let span = |v: &[(&str, &str)]| -> Option<i32> {
                let get = |n: &str| v.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);
                let from: Date = get("from")?[..10].parse().ok()?;
                let to: Date = get("to")?[..10].parse().ok()?;
                Some(to.days_since(from) + 1)
            };
            if span(variables).is_some_and(|s| s > 20) {
                return data_of(
                    &json!({"data": null, "errors": [{"type": "RESOURCE_LIMITS_EXCEEDED", "message": "Resource limits for this query exceeded."}]}),
                );
            }
            self.0.query(query, variables)
        }
    }

    #[test]
    fn a_window_too_heavy_for_github_is_split() {
        let heavy = Heavy(Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        });
        let observed: Date = "2026-03-31".parse().unwrap();
        let snapshot = collect(&heavy, "octo", observed, None, false, &mut |_| {}).unwrap();
        assert_eq!(snapshot.days.len(), 90);
        assert_eq!(snapshot.truncated_windows, []);
    }

    /// Times out on windows longer than 20 days, as GitHub's gateway does for
    /// a busy quarter it can't answer in time.
    struct Slow(Fake);

    impl GraphQl for Slow {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            let get = |n: &str| variables.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);
            if let (Some(from), Some(to)) = (get("from"), get("to")) {
                let from: Date = from[..10].parse().unwrap();
                let to: Date = to[..10].parse().unwrap();
                if to.days_since(from) + 1 > 20 {
                    return Err(Error::Collect(
                        "`gh api graphql` failed: gh: HTTP 504. Check `gh auth status`, or set GH_TOKEN"
                            .into(),
                    ));
                }
            }
            self.0.query(query, variables)
        }
    }

    #[test]
    fn a_window_github_times_out_on_is_split() {
        let slow = Slow(Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        });
        let observed: Date = "2026-03-31".parse().unwrap();
        let snapshot = collect(&slow, "octo", observed, None, false, &mut |_| {}).unwrap();
        assert_eq!(snapshot.days.len(), 90);
        assert_eq!(snapshot.truncated_windows, []);
    }

    /// Leaves a day out of a long window's calendar, then times out when the
    /// window is asked again.
    struct ShortThenSlow(Fake, RefCell<Vec<String>>);

    impl GraphQl for ShortThenSlow {
        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            let get = |n: &str| variables.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);
            let (Some(from), Some(to)) = (get("from"), get("to")) else {
                return self.0.query(query, variables);
            };
            let long = to[..10]
                .parse::<Date>()
                .unwrap()
                .days_since(from[..10].parse().unwrap())
                + 1
                > 20;
            if !long {
                return self.0.query(query, variables);
            }
            let key = format!("{from}{to}");
            if self.1.borrow().contains(&key) {
                return Err(Error::Collect(
                    "`gh api graphql` failed: gh: HTTP 502".into(),
                ));
            }
            self.1.borrow_mut().push(key);
            let mut data = self.0.query(query, variables)?;
            let weeks = data
                .pointer_mut("/user/contributionsCollection/contributionCalendar/weeks")
                .and_then(Value::as_array_mut)
                .unwrap();
            weeks.last_mut().unwrap()["contributionDays"]
                .as_array_mut()
                .unwrap()
                .pop();
            Ok(data)
        }
    }

    #[test]
    fn a_window_github_times_out_on_when_asked_again_is_split() {
        let flaky = ShortThenSlow(
            Fake {
                split_above: 1000,
                calls: RefCell::new(0),
            },
            RefCell::new(Vec::new()),
        );
        let observed: Date = "2026-03-31".parse().unwrap();
        let snapshot = collect(&flaky, "octo", observed, None, false, &mut |_| {}).unwrap();
        assert_eq!(snapshot.days.len(), 90);
    }

    /// A snapshot collected through 2026-10-31 by the fake, with a marker:
    /// 2026-02-10 holds 99 contributions.
    fn earlier() -> Snapshot {
        let fake = Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        };
        let mut s = collect(&fake, "octo", d("2026-10-31"), None, false, &mut |_| {}).unwrap();
        let day = s
            .days
            .iter_mut()
            .find(|x| x.date == d("2026-02-10"))
            .unwrap();
        day.total = 99;
        s
    }

    /// Window queries a collect through 2026-11-15 makes with `previous`,
    /// and whether the marker survived.
    fn again(previous: &Snapshot) -> (usize, bool) {
        let fake = Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        };
        let s = collect(
            &fake,
            "octo",
            d("2026-11-15"),
            Some(previous),
            false,
            &mut |_| {},
        )
        .unwrap();
        let marker = s
            .days
            .iter()
            .any(|x| x.date == d("2026-02-10") && x.total == 99);
        // Minus the user, languages and archived queries.
        (*fake.calls.borrow() - 3, marker)
    }

    /// `earlier()` with a starstruck x2 reached on two known days.
    fn with_eggs() -> Snapshot {
        let mut s = earlier();
        s.achievements.insert("starstruck".into(), 2);
        s.achievement_dates
            .insert("starstruck".into(), vec![d("2025-01-10"), d("2025-06-01")]);
        s
    }

    /// `Fake` with an achievements page of a starstruck x2 and a yolo, counting the
    /// detail pages asked for.
    struct Paged {
        fake: Fake,
        details: RefCell<usize>,
    }

    impl GraphQl for Paged {
        fn fetch_page(&self, url: &str) -> Option<String> {
            if url.ends_with("/detail") {
                *self.details.borrow_mut() += 1;
                return None;
            }
            Some(
                r#"<a href="/octo?achievement=starstruck&amp;tab=achievements"><span class="achievement-tier-label--gold">x2</span></a><a href="/octo?achievement=yolo&amp;tab=achievements"></a>"#
                    .into(),
            )
        }

        fn query(&self, query: &str, variables: &[(&str, &str)]) -> Result<Value, Error> {
            self.fake.query(query, variables)
        }
    }

    #[test]
    fn only_tiers_above_the_first_are_checked_again() {
        let api = Paged {
            fake: Fake {
                split_above: 1000,
                calls: RefCell::new(0),
            },
            details: RefCell::new(0),
        };
        // Starstruck x2 has a tier to check; YOLO has only its first.
        let mut previous = with_eggs();
        previous.achievements.insert("yolo".into(), 1);
        previous
            .achievement_dates
            .insert("yolo".into(), vec![d("2025-03-19")]);
        let s = collect(
            &api,
            "octo",
            d("2026-11-15"),
            Some(&previous),
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(*api.details.borrow(), 1, "only starstruck's history");
        assert_eq!(
            s.achievement_dates["starstruck"], previous.achievement_dates["starstruck"],
            "no history found: the recorded dates stay"
        );
        assert_eq!(s.achievements["yolo"], 1, "the page lists yolo");
        assert_eq!(
            s.achievement_dates["yolo"], previous.achievement_dates["yolo"],
            "a first tier keeps its date"
        );
    }

    #[test]
    fn an_unreachable_achievements_page_keeps_the_eggs() {
        // `Fake` can't fetch pages, like GitHub answering 429.
        let fake = Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        };
        let previous = with_eggs();
        let s = collect(
            &fake,
            "octo",
            d("2026-11-15"),
            Some(&previous),
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(s.achievements, previous.achievements);
        assert_eq!(s.achievement_dates, previous.achievement_dates);
    }

    #[test]
    fn a_full_collect_keeps_the_tier_dates() {
        let fake = Fake {
            split_above: 1000,
            calls: RefCell::new(0),
        };
        let previous = with_eggs();
        let s = collect(
            &fake,
            "octo",
            d("2026-11-15"),
            Some(&previous),
            true,
            &mut |_| {},
        )
        .unwrap();
        // Minus the user, languages and archived queries: every quarter of 2026 again.
        assert_eq!(*fake.calls.borrow() - 3, 4, "full fetches every day again");
        assert_eq!(s.achievement_dates, previous.achievement_dates);
    }

    #[test]
    fn a_previous_snapshot_is_refetched_from_the_quarter_before() {
        let (windows, marker) = again(&earlier());
        assert_eq!(windows, 2, "2026-07..09 and 2026-10..11-15 only");
        assert!(marker, "older days are kept as they were");
    }

    #[test]
    fn an_unusable_snapshot_means_a_full_collect() {
        let full = 4; // the four quarters of 2026
        let mut other = earlier();
        other.account_id = 7;
        assert_eq!(again(&other), (full, false), "another account");
        let mut old = earlier();
        old.schema = crate::snapshot::LEGACY_SCHEMA;
        assert_eq!(again(&old), (full, false), "schema 1");
        let mut version = earlier();
        version.collected_with = "gitbonsai 0.0.1".into();
        assert_eq!(again(&version), (full, false), "another version");
        let mut stale = earlier();
        stale.days.retain(|x| x.date < d("2026-03-01"));
        stale.observed_on = d("2026-03-31");
        stale.range.to = stale.observed_on;
        assert_eq!(again(&stale), (full, false), "it ends before the refetch");
        // The account's history now starts earlier than the snapshot's (an
        // imported repository, a linked email): fetch it all again.
        let mut late = earlier();
        late.days.retain(|x| x.date >= d("2026-02-01"));
        late.range.from = d("2026-02-01");
        late.days[0].total = 99;
        let (windows, _) = again(&late);
        assert_eq!(windows, full, "history before the snapshot's start");
    }
}
