//! DataCite's public copy of arXiv DOI metadata, used when the primary sources are unavailable.

use std::collections::HashSet;

use serde_json::Value;

use crate::args::Args;
use crate::engine::Found;
use crate::filter::Filter;
use crate::model::Paper;
use crate::net::{enc, Net, Ttl};

const API: &str = "https://api.datacite.org/dois";
const IDS_BATCH: usize = 50;
const PAGE_SIZE: usize = 100;
const MAX_WINDOW: usize = 10_000;

fn with_mailto(mut url: String, net: &Net) -> String {
    if let Some(mailto) = &net.mailto {
        url.push_str("&mailto=");
        url.push_str(&enc(mailto));
    }
    url
}

fn ids_url(net: &Net, ids: &[String]) -> String {
    let query = format!(
        "doi:({})",
        ids.iter().map(|id| format!("\"10.48550/arxiv.{}\"", id.to_ascii_lowercase())).collect::<Vec<_>>().join(" OR ")
    );
    with_mailto(format!("{API}?client-id=arxiv.content&query={}&page%5Bsize%5D={IDS_BATCH}", enc(&query)), net)
}

fn strings<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn text(value: &Value, key: &str) -> Option<String> {
    let s = value.get(key)?.as_str()?;
    // DataCite keeps XML entities from the arXiv feed ("--&gt;")
    let clean = crate::html::decode_entities(s).split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then_some(clean)
}

fn author(value: &Value) -> Option<String> {
    match (text(value, "givenName"), text(value, "familyName")) {
        (Some(given), Some(family)) => Some(format!("{given} {family}")),
        _ => {
            let name = text(value, "name")?;
            if value.get("nameType").and_then(Value::as_str) == Some("Personal") {
                if let Some((family, given)) = name.split_once(',') {
                    return Some(format!("{} {}", given.trim(), family.trim()));
                }
            }
            Some(name)
        }
    }
}

fn is_id(id: &str) -> bool {
    crate::cmd::looks_like_id(id) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'/'))
}

fn valid_date(s: &str) -> bool {
    let Some(day) = s.get(..10) else { return false };
    let b = day.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || !b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (day[..4].parse::<i64>(), day[5..7].parse::<u32>(), day[8..10].parse::<u32>()) else { return false };
    (1..=12).contains(&month) && day > 0 && day <= crate::dates::days_in_month(year, month)
}

/// `35K92`, `05C`, `68-XX`, `03Exx`: two digits, a letter or dash, then two digits or `xx` (never a year like `2020`).
fn is_msc(t: &str) -> bool {
    let b = t.as_bytes();
    let head = b.len() >= 3 && b[0].is_ascii_digit() && b[1].is_ascii_digit() && (b[2].is_ascii_alphabetic() || b[2] == b'-');
    head && (b.len() == 3 || (b.len() == 5 && b[3..].iter().all(|c| c.is_ascii_digit() || matches!(c, b'x' | b'X'))))
}

fn paper(item: &Value) -> Option<Paper> {
    let attrs = item.get("attributes")?;
    let doi = item.get("id").and_then(Value::as_str).or_else(|| attrs.get("doi").and_then(Value::as_str))?.to_ascii_lowercase();
    let id = doi.strip_prefix("10.48550/arxiv.")?.to_string();
    if !is_id(&id) {
        return None;
    }
    // arXiv metadata is complete here except the journal reference (partial bit 4); MSC classes are
    // mirrored as subjects, so an absent MSC subject means the paper has none (enriched bit 2)
    let mut p = Paper { id, partial: 4, enriched: 2, ..Paper::default() };
    p.title = strings(attrs, "titles").find_map(|t| text(t, "title")).unwrap_or_default();
    p.authors = strings(attrs, "creators").filter_map(author).collect();
    for creator in strings(attrs, "creators") {
        for affiliation in strings(creator, "affiliation") {
            let name = affiliation.as_str().map(str::to_string).or_else(|| text(affiliation, "name"));
            if let Some(name) = name.filter(|n| !n.is_empty()) {
                if !p.affs.contains(&name) {
                    p.affs.push(name);
                }
            }
        }
    }
    for subject in strings(attrs, "subjects") {
        let scheme = subject.get("subjectScheme").and_then(Value::as_str).unwrap_or("");
        let Some(value) = text(subject, "subject") else { continue };
        if scheme.eq_ignore_ascii_case("arxiv") {
            let category = value.rsplit_once('(').and_then(|(_, c)| c.strip_suffix(')')).unwrap_or(&value).trim();
            if !category.is_empty() && category.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')) && !p.cats.iter().any(|c| c == category) {
                p.cats.push(category.to_string());
            }
        } else if scheme.eq_ignore_ascii_case("msc") {
            // "20F55, 14M15" and "05C25 (Primary) 03C50 (Secondary)" both occur: keep only the codes
            let codes = value
                .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
                .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
                .filter(|t| is_msc(t));
            p.msc.extend(codes.map(str::to_string));
        }
    }
    // the author-reported journal DOI is published as a relation to a non-arXiv DOI. A record that lists several
    // (the article and later errata) cannot be told apart reliably, so no DOI is claimed for it (partial bit 32)
    let mut dois: Vec<String> = strings(attrs, "relatedIdentifiers")
        .filter(|r| r.get("relatedIdentifierType").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("doi")))
        .filter(|r| matches!(r.get("relationType").and_then(Value::as_str), Some("IsVersionOf" | "IsIdenticalTo")))
        .filter_map(|r| text(r, "relatedIdentifier"))
        .filter(|d| !d.to_ascii_lowercase().starts_with("10.48550/arxiv."))
        .collect();
    dois.sort();
    dois.dedup();
    match dois.len() {
        0 => {}
        1 => p.doi = dois.pop(),
        _ => p.partial |= 32,
    }
    for description in strings(attrs, "descriptions") {
        match description.get("descriptionType").and_then(Value::as_str) {
            Some("Abstract") if p.abs.is_empty() => p.abs = text(description, "description").unwrap_or_default(),
            Some("Other") if p.comment.is_none() => p.comment = text(description, "description"),
            _ => {}
        }
    }
    let submitted: Vec<(u32, String)> = strings(attrs, "dates")
        // a withdrawn revision carries its date under "Withdrawn" instead of "Submitted"
        .filter(|d| matches!(d.get("dateType").and_then(Value::as_str), Some("Submitted" | "Withdrawn")))
        .filter_map(|d| {
            // "v2" or, for withdrawals, "v2; <reason>"
            let version = d.get("dateInformation").and_then(Value::as_str).and_then(|s| s.trim().split(|c: char| c == ';' || c.is_whitespace()).next()?.trim_start_matches(['v', 'V']).parse::<u32>().ok())?;
            let date = text(d, "date")?;
            valid_date(&date).then_some((version, date))
        })
        .collect();
    p.ver = attrs.get("version").and_then(|v| v.as_str().and_then(|s| s.trim_start_matches(['v', 'V']).parse().ok()).or_else(|| v.as_u64().and_then(|n| u32::try_from(n).ok())))
        .unwrap_or_else(|| submitted.iter().map(|(v, _)| *v).max().unwrap_or(0));
    if let Some((_, first)) = submitted.iter().find(|(v, _)| *v == 1) {
        p.published = first.clone();
    } else {
        p.published = crate::openalex::id_month(&p.id).unwrap_or_default();
        p.partial |= 8;
    }
    if let Some((_, last)) = submitted.iter().find(|(v, _)| *v == p.ver) {
        p.updated = last.clone();
    } else {
        p.updated = p.published.clone();
        p.partial |= 16;
    }
    Some(p)
}

struct Page {
    papers: Vec<Paper>,
    rows: usize,
    total: usize,
}

fn parse_page(body: &str, limit: usize) -> Result<Page, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("DataCite: invalid JSON: {e}"))?;
    let rows = value.get("data").and_then(Value::as_array).ok_or_else(|| "DataCite: response lacks a data array".to_string())?;
    Ok(Page {
        papers: rows.iter().take(limit).filter_map(paper).collect(),
        rows: rows.len().min(limit),
        total: value.get("meta").and_then(|m| m.get("total")).and_then(Value::as_u64).unwrap_or(rows.len() as u64) as usize,
    })
}

/// Fetch versionless arXiv IDs in batches; only DOI records belonging to arXiv are accepted. A failing batch
/// keeps what earlier batches returned and reports the unresolved ids; it is an error only when nothing came back.
pub async fn ids(net: &Net, ids: &[String]) -> Result<Vec<Paper>, String> {
    let valid: Vec<String> = ids.iter().filter(|id| is_id(id)).cloned().collect();
    let mut out = Vec::new();
    let mut failure: Option<(usize, String)> = None;
    for (n, chunk) in valid.chunks(IDS_BATCH).enumerate() {
        let url = ids_url(net, chunk);
        let page = match net.get_text(&url, Ttl::Api).await {
            Ok(body) => body.ok_or_else(|| "DataCite returned 404".to_string()).and_then(|b| parse_page(&b, usize::MAX)),
            Err(e) => Err(e),
        };
        match page {
            Ok(page) => {
                let wanted: HashSet<&str> = chunk.iter().map(String::as_str).collect();
                out.extend(page.papers.into_iter().filter(|p| wanted.contains(p.id.as_str())));
            }
            Err(e) => {
                failure = Some((n * IDS_BATCH, e));
                break;
            }
        }
    }
    if let Some((from, e)) = failure {
        if out.is_empty() {
            return Err(e);
        }
        net.degrade(format!("DataCite lookup stopped early, {} id(s) unresolved: {e}", valid.len() - from));
    }
    if !out.is_empty() {
        net.degrade("metadata via DataCite: records may lag arXiv and journal details may be missing");
        if out.iter().any(|p| p.partial & 8 != 0) {
            net.degrade("some DataCite records have only an approximate submission date");
        }
        if out.iter().any(|p| p.partial & 16 != 0) {
            net.degrade("some DataCite records have an unknown update date");
        }
        if out.iter().any(|p| p.partial & 32 != 0) {
            net.degrade("some DataCite records list several DOIs (article and errata): none is shown");
        }
    }
    Ok(out)
}

fn categories(a: &Args, flag: &str) -> Result<Vec<Vec<String>>, String> {
    a.groups(flag)
        .into_iter()
        .map(|group| {
            let mut result = Vec::new();
            for item in group {
                let resolved = crate::taxonomy::resolve(&item);
                if resolved.is_empty() {
                    return Err(format!("unknown category {item:?} (see `arx cats {item}`)"));
                }
                for pattern in resolved {
                    let expanded: Vec<String> = if let Some(prefix) = pattern.strip_suffix('*') {
                        // legacy papers sit under the bare archive name ("astro-ph/0302495"), not a subcategory
                        let archive = prefix.strip_suffix('.').filter(|a| !a.is_empty()).map(str::to_string);
                        archive
                            .into_iter()
                            .chain(crate::taxonomy::all().iter().filter(|c| c.id.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase())).map(|c| c.id.to_string()))
                            .collect()
                    } else {
                        vec![pattern]
                    };
                    for category in expanded {
                        if !result.contains(&category) {
                            result.push(category);
                        }
                    }
                }
            }
            Ok(result)
        })
        .collect()
}

fn category_match(p: &Paper, groups: &[Vec<String>]) -> bool {
    groups.iter().all(|g| g.iter().any(|want| p.cats.iter().any(|cat| cat.eq_ignore_ascii_case(want))))
}

/// Field-scoped text conditions that DataCite cannot express exactly: its query narrows the scan, then every
/// record is verified locally against the arXiv field (plain words and quoted phrases, word-bounded).
#[derive(Default)]
struct TextRules {
    /// all must occur in the abstract
    abs: Vec<String>,
    /// all must occur in the arXiv comment
    co: Vec<String>,
    /// per `--kw` group, one term must occur in the title or abstract
    kw: Vec<Vec<String>>,
    /// none may occur in the title or abstract
    not: Vec<String>,
}

/// Lowercase words and quoted phrases of a text expression; OR, NOT and parentheses are not evaluated locally.
fn plain_terms(flag: &str, value: &str) -> Result<Vec<String>, String> {
    let expr = crate::fallback::text_expr(value)?;
    let (mut terms, mut cur, mut quoted, mut was_quoted) = (Vec::new(), String::new(), false, false);
    for c in expr.chars().chain(std::iter::once(' ')) {
        match c {
            '"' => {
                quoted = !quoted;
                was_quoted = true;
            }
            ' ' if !quoted => {
                if !cur.is_empty() {
                    let term = std::mem::take(&mut cur);
                    // operators and grouping only count outside quotes: a quoted "SU(2) gauge theory" is a phrase
                    let literal = std::mem::take(&mut was_quoted);
                    if !literal && (matches!(term.as_str(), "OR" | "NOT") || term.contains(['(', ')'])) {
                        return Err(format!("DataCite fallback supports only plain words and quoted phrases in --{flag}"));
                    }
                    if literal || term != "AND" {
                        terms.push(term.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase());
                    }
                }
            }
            c => cur.push(c),
        }
    }
    Ok(terms)
}

/// `--kw` / `--not` items are phrases (as on the arXiv path).
fn phrase(item: &str) -> Result<Option<String>, String> {
    if item.contains(['*', '?']) {
        return Err("fallback searches cannot evaluate arXiv wildcards (* ?)".into());
    }
    // parentheses are literal inside the quoted DataCite phrase; quote and backslash would break it
    let t = item.trim().trim_matches('"').replace(['"', '\\'], " ").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    Ok((!t.is_empty()).then_some(t))
}

fn has_term(hay: &str, term: &str) -> bool {
    let hay = hay.to_lowercase();
    hay.match_indices(term).any(|(i, m)| {
        hay[..i].chars().next_back().map_or(true, |c| !c.is_alphanumeric()) && hay[i + m.len()..].chars().next().map_or(true, |c| !c.is_alphanumeric())
    })
}

impl TextRules {
    fn parse(a: &Args) -> Result<TextRules, String> {
        let mut r = TextRules::default();
        for v in a.all("abs") {
            r.abs.extend(plain_terms("abs", v)?);
        }
        for v in a.all("co") {
            r.co.extend(plain_terms("co", v)?);
        }
        for g in a.groups("kw") {
            let group = g.iter().map(|k| phrase(k)).collect::<Result<Vec<_>, _>>()?.into_iter().flatten().collect::<Vec<_>>();
            if !group.is_empty() {
                r.kw.push(group);
            }
        }
        for g in a.groups("not") {
            for k in g {
                r.not.extend(phrase(&k)?);
            }
        }
        Ok(r)
    }

    fn matches(&self, p: &Paper) -> bool {
        let both = |t: &str| has_term(&p.title, t) || has_term(&p.abs, t);
        self.abs.iter().all(|t| has_term(&p.abs, t))
            && self.co.iter().all(|t| p.comment.as_deref().is_some_and(|c| has_term(c, t)))
            && self.kw.iter().all(|g| g.iter().any(|t| both(t)))
            && !self.not.iter().any(|t| both(t))
    }
}

fn quoted_all(terms: &[String], op: &str) -> String {
    terms.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(op)
}

/// `--since`/`--until` as the latest lower and earliest upper bound.
fn bounds(a: &Args) -> Result<(Option<crate::dates::Ymd>, Option<crate::dates::Ymd>), String> {
    let now = crate::dates::today();
    let mut since = None;
    for s in a.all("since") {
        let d = crate::dates::parse_bound(s, false, now)?;
        since = Some(since.map_or(d, |c: crate::dates::Ymd| c.max(d)));
    }
    let mut until = None;
    for s in a.all("until") {
        let d = crate::dates::parse_bound(s, true, now)?;
        until = Some(until.map_or(d, |c: crate::dates::Ymd| c.min(d)));
    }
    if since.zip(until).is_some_and(|(s, u)| s > u) {
        return Err("--since is after --until".into());
    }
    Ok((since, until))
}

/// Query terms for one `--au` name. DataCite's index is accent-sensitive in both directions, so besides the
/// folded surname token the query carries the surname as written ("Erd\u{151}s") and every single-letter
/// wildcard variant of the token ("erd?s"); the local author filter then verifies each record.
fn author_terms(name: &str) -> Vec<String> {
    let token = crate::fuzzy::AuthorQ::new(name).api_token();
    if token.is_empty() {
        return Vec::new();
    }
    let mut terms: Vec<String> = name
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .find(|w| !w.is_empty() && !w.eq_ignore_ascii_case(&token) && crate::fuzzy::fold(w) == token && !w.contains('"'))
        .map(|w| format!("\"{}\"", w.replace('\u{2019}', "'")))
        .into_iter()
        .collect();
    terms.push(token.clone());
    if token.len() <= 16 && token.bytes().all(|b| b.is_ascii_lowercase()) {
        // the first letter stays fixed: leading wildcards are expensive and rarely needed
        terms.extend((1..token.len()).map(|i| format!("{}?{}", &token[..i], &token[i + 1..])));
    }
    terms
}

/// Neutralise Lucene syntax in an arXiv text expression: a literal "BERT:" must not become a field selector,
/// "+" / "&&" must not leave dangling operators and "-1" is a word, not an exclusion. Quoted phrases, AND/OR
/// and grouping parentheses are kept; operators left without two operands are dropped.
fn lucene_safe(expr: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let (mut cur, mut quoted) = (String::new(), false);
    for c in expr.chars().chain(std::iter::once(' ')) {
        if c == '"' {
            quoted = !quoted;
        }
        let c = if !quoted && matches!(c, ':' | '^' | '~' | '[' | ']' | '{' | '}' | '\\' | '/' | '!' | '+' | '&' | '|') { ' ' } else { c };
        if c.is_whitespace() && !quoted {
            if !cur.is_empty() {
                let token = std::mem::take(&mut cur);
                let token = if token.starts_with('"') { token } else { token.trim_start_matches('-').to_string() };
                if !token.is_empty() {
                    tokens.push(token);
                }
            }
        } else {
            cur.push(c);
        }
    }
    let is_op = |t: &str| t == "AND" || t == "OR";
    loop {
        let before = tokens.len();
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let t = tokens[i].as_str();
            if t == "(" && tokens.get(i + 1).is_some_and(|n| n == ")") {
                i += 2;
                continue;
            }
            if is_op(t) {
                let left = out.last().is_some_and(|p| !is_op(p) && p != "(");
                let right = tokens.get(i + 1).is_some_and(|n| !is_op(n) && n != ")");
                if !(left && right) {
                    i += 1;
                    continue;
                }
            }
            out.push(tokens[i].clone());
            i += 1;
        }
        tokens = out;
        if tokens.len() == before {
            break;
        }
    }
    tokens.join(" ")
}

/// First month of the `YYMM.NNNNN` arXiv id scheme; earlier ids look like `math/0309285`.
const NEW_IDS: (i64, u32) = (2007, 4);
/// How many months after the submission month an arXiv id may still be assigned (moderation holds).
const ID_SLACK_MONTHS: i64 = 2;

/// Query clause that keeps the scan inside the submission window. A record's id month is its submission month
/// or, for papers held in moderation, up to a couple of months later, so the upper id bound keeps two months of
/// slack (longer holds can be missed); the lower bound is exact and the post-fetch check stays exact.
/// New-style ids are range-queried on the DOI; old-style ones only carry the year (publicationYear).
fn date_clause(since: Option<crate::dates::Ymd>, until: Option<crate::dates::Ymd>) -> Option<String> {
    if since.is_none() && until.is_none() {
        return None;
    }
    let yymm = |(y, m): (i64, u32)| format!("{:02}{:02}", y % 100, m);
    let include_old = since.map_or(true, |s| (s.0, s.1) < NEW_IDS);
    let include_new = until.map_or(true, |u| (u.0, u.1) >= NEW_IDS);
    let mut parts = Vec::new();
    if include_old {
        let lo = since.map_or("*".to_string(), |s| s.0.to_string());
        let hi = until.filter(|u| (u.0, u.1) < NEW_IDS).map_or(NEW_IDS.0, |u| u.0 + 1);
        parts.push(format!("publicationYear:[{lo} TO {hi}]"));
    }
    if include_new {
        let lo = since.filter(|s| (s.0, s.1) >= NEW_IDS).map_or(yymm(NEW_IDS), |s| yymm((s.0, s.1)));
        // numeric ids only: an open "*" bound would also admit legacy ids ("math/...") which sort after digits;
        // two-digit years cannot express anything past 2098, so such an upper bound stays at the numeric maximum
        let hi = until.filter(|u| u.0 < 2098).map_or("10.48550/arxiv.9999.99999".to_string(), |u| {
            let months = u.0 * 12 + i64::from(u.1) - 1 + ID_SLACK_MONTHS;
            format!("10.48550/arxiv.{}.99999", yymm((months / 12, (months % 12) as u32 + 1)))
        });
        parts.push(format!("doi:[10.48550/arxiv.{lo} TO {hi}]"));
    }
    Some(if parts.len() == 1 { parts.remove(0) } else { format!("({})", parts.join(" OR ")) })
}

/// `text_expr` followed by `lucene_safe`; a constraint made only of punctuation is an error, not "no constraint".
fn safe_text(value: &str) -> Result<String, String> {
    let expr = crate::fallback::text_expr(value)?;
    let safe = lucene_safe(&expr);
    if safe.is_empty() && !expr.is_empty() {
        return Err(format!("DataCite fallback cannot search for punctuation only: {value:?}"));
    }
    Ok(safe)
}

fn search_query(a: &Args, includes: &[Vec<String>], rules: &TextRules) -> Result<Option<String>, String> {
    for flag in ["jr", "tag", "id"] {
        if a.flag(flag) {
            return Err(format!("DataCite fallback cannot safely apply --{flag}"));
        }
    }
    let mut units = Vec::new();
    // free text: the positional words and --all only (--kw/--not are title+abstract rules verified locally)
    for e in std::iter::once(a.pos.join(" ")).chain(a.all("all").into_iter().map(String::from)) {
        if !e.trim().is_empty() {
            let t = safe_text(&e)?;
            if !t.is_empty() {
                units.push(if t.contains(" OR ") { format!("({t})") } else { t });
            }
        }
    }
    for group in &rules.kw {
        let any = quoted_all(group, " OR ");
        units.push(format!("(titles.title:({any}) OR descriptions.description:({any}))"));
    }
    if !rules.abs.is_empty() {
        units.push(format!("descriptions.description:({})", quoted_all(&rules.abs, " AND ")));
    }
    if !rules.co.is_empty() {
        units.push(format!("descriptions.description:({})", quoted_all(&rules.co, " AND ")));
    }
    // an update date is any time after the submission, so --upd can only bound the submission from above
    let (since, until) = bounds(a)?;
    units.extend(date_clause(if a.flag("upd") { None } else { since }, until));
    for title in a.all("ti") {
        let t = safe_text(title)?;
        if !t.is_empty() {
            units.push(format!("titles.title:({t})"));
        }
    }
    for group in a.groups("au") {
        let authors: Vec<String> = group.iter().flat_map(|name| author_terms(name)).collect();
        if !authors.is_empty() {
            units.push(format!("creators.name:({})", authors.join(" OR ")));
        }
    }
    for group in includes {
        let subjects = group.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(" OR ");
        if !subjects.is_empty() {
            units.push(format!("subjects.subject:({subjects})"));
        }
    }
    Ok((!units.is_empty()).then(|| units.join(" AND ")))
}

fn search_url(net: &Net, query: Option<&str>, sort: &str, page: usize) -> String {
    let mut url = format!("{API}?client-id=arxiv.content&sort={sort}&page%5Bsize%5D={PAGE_SIZE}&page%5Bnumber%5D={page}");
    if let Some(query) = query {
        url.push_str("&query=");
        url.push_str(&enc(query));
    }
    with_mailto(url, net)
}

/// Search the independently indexed DataCite metadata; results are always marked as substitutes.
pub async fn search(net: &Net, a: &Args) -> Result<Found, String> {
    let built = crate::query::build(a, 1)?;
    if built.sq.is_none() && built.ids.is_empty() {
        return Err("empty query: give text, --au/--cat/--since ...".into());
    }
    let includes = categories(a, "cat")?;
    let excludes = categories(a, "xcat")?;
    let rules = TextRules::parse(a)?;
    let query = search_query(a, &includes, &rules)?;
    let filter = Filter::from_args(a)?;
    filter.check_provenance(&Paper { partial: 4, ..Paper::default() })?;
    if net.via == crate::net::Via::Dc && filter.needs_insts() {
        return Err("institution enrichment needs other sources, which --via dc never fetches".into());
    }
    let n = a.num::<usize>("n").unwrap_or(10).clamp(1, crate::engine::MAX_ROWS);
    let skip = a.num::<usize>("skip").unwrap_or(0);
    let want = n.saturating_add(skip);
    if want > MAX_WINDOW {
        return Err(format!("DataCite fallback can scan at most {MAX_WINDOW} results (--skip + -n)"));
    }
    let scan = a.num::<usize>("scan").unwrap_or(400).min(MAX_WINDOW).max(want);
    let (since, until) = bounds(a)?;
    let fmt = |d: crate::dates::Ymd| format!("{:04}-{:02}-{:02}", d.0, d.1, d.2);
    let (since, until) = (since.map(fmt), until.map(fmt));
    let (sort, by_date) = match (built.sort_by, built.order) {
        ("relevance", _) => ("relevance", false),
        ("lastUpdatedDate", "ascending") => ("updated", true),
        ("lastUpdatedDate", _) => ("-updated", true),
        (_, "ascending") => ("created", true),
        _ => ("-created", true),
    };
    let (mut page, mut scanned) = (1usize, 0usize);
    let mut seen = HashSet::new();
    let mut matches = Vec::new();
    let (mut missing_categories, mut unreadable_records) = (0usize, 0usize);
    let (mut approximate_dates, mut approximate_updates, mut ambiguous_dois) = (0usize, 0usize, 0usize);
    loop {
        let url = search_url(net, query.as_deref(), sort, page);
        let fetched = net.get_text(&url, Ttl::Api).await.and_then(|b| b.ok_or_else(|| "DataCite returned 404".to_string())).and_then(|body| parse_page(&body, scan - scanned));
        let result = match fetched {
            Ok(result) => result,
            Err(e) if page > 1 => {
                net.degrade(format!("DataCite page {page} unavailable, results cover only the first {scanned} scanned record(s): {e}"));
                break;
            }
            Err(e) => return Err(e),
        };
        scanned += result.rows;
        unreadable_records += result.rows - result.papers.len();
        let mut candidates = Vec::new();
        for mut p in result.papers {
            if !seen.insert(p.id.clone()) {
                continue;
            }
            if p.cats.is_empty() && (!includes.is_empty() || !excludes.is_empty()) {
                missing_categories += 1;
                continue;
            }
            if !category_match(&p, &includes) || excludes.iter().any(|g| category_match(&p, std::slice::from_ref(g))) {
                continue;
            }
            let approximate = p.partial & 8 != 0;
            let approximate_update = p.partial & 16 != 0;
            if approximate {
                approximate_dates += 1;
            }
            if approximate_update {
                approximate_updates += 1;
            }
            if p.partial & 32 != 0 {
                ambiguous_dois += 1;
            }
            let date = if a.flag("upd") { p.updated_date() } else { p.date() };
            let date_matches = if date.is_empty() && (since.is_some() || until.is_some()) {
                false
            } else if approximate && !a.flag("upd") {
                crate::fallback::month_in_range(date, since.as_deref(), until.as_deref())
            } else if a.flag("upd") && approximate_update && (since.is_some() || until.is_some()) {
                false
            } else {
                since.as_deref().map_or(true, |s| date >= s) && until.as_deref().map_or(true, |u| date <= u)
            };
            if date_matches && rules.matches(&p) && filter.pass_meta(&mut p) {
                candidates.push(p);
            }
        }
        if let Err(e) = crate::engine::enrich(net, &mut candidates, filter.needs_insts(), filter.needs_msc()).await {
            if matches.is_empty() {
                return Err(e);
            }
            net.degrade(format!("page {page} could not be checked ({e}); results cover only the verified matches of the first {} scanned record(s)", scanned - result.rows));
            break;
        }
        matches.extend(candidates.into_iter().filter(|p| filter.pass_enriched(p)));
        if (!by_date && matches.len() >= want) || result.rows < PAGE_SIZE || scanned >= scan || scanned >= result.total {
            break;
        }
        page += 1;
    }
    if by_date {
        crate::engine::sort_local(&mut matches, built.sort_by, built.order);
    }
    net.degrade("results via DataCite: records may lag arXiv, text matching can differ, and date ordering covers only the scanned window; journal details may be missing");
    if missing_categories > 0 {
        net.degrade(format!("{missing_categories} DataCite record(s) omitted because categories were missing"));
    }
    if a.flag("published") || a.flag("accepted") {
        net.degrade("--published/--accepted via DataCite match only records with a DOI or an acceptance note in the comment: journal references are unavailable, so some matching papers may be missing");
    }
    if unreadable_records > 0 {
        net.degrade(format!("{unreadable_records} DataCite record(s) omitted because they lacked a usable arXiv ID"));
    }
    if approximate_dates > 0 {
        net.degrade(format!("{approximate_dates} DataCite record(s) have only an approximate submission date"));
    }
    if approximate_updates > 0 {
        net.degrade(format!("{approximate_updates} DataCite record(s) have an unknown update date"));
    }
    if ambiguous_dois > 0 {
        net.degrade(format!("{ambiguous_dois} DataCite record(s) list several DOIs (article and errata): none is shown"));
    }
    Ok(Found { papers: matches.into_iter().skip(skip).take(n).collect(), total: None, scan_to: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const FIXTURE: &str = include_str!("../tests/fixtures/datacite_arxiv.json");

    fn test_net(name: &str, options: &[&str]) -> (PathBuf, Net) {
        let dir = std::env::temp_dir().join(format!("arx-datacite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut net = Net::for_test(&dir, options);
        net.oa_key = None;
        net.mailto = None;
        (dir, net)
    }

    fn cooling(dir: &std::path::Path, key: &str) {
        let now = crate::dates::unix_ms();
        std::fs::write(dir.join(format!("cool-{key}")), format!("{} 1 {now}", now + 60_000)).unwrap();
    }

    fn args(v: &[&str]) -> Args {
        crate::args::parse(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[tokio::test]
    async fn lookup_recovers_from_two_unavailable_sources_and_keeps_id_order() {
        let (dir, net) = test_net("lookup", &[]);
        cooling(&dir, "api");
        cooling(&dir, "api.openalex.org");
        let ids = vec!["math/0309285".to_string(), "1706.03762".to_string()];
        net.cache_put(&ids_url(&net, &ids), Some(FIXTURE.as_bytes()));
        let papers = crate::engine::fetch_ids(&net, &ids).await.unwrap();
        assert_eq!(papers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["math/0309285", "1706.03762"]);
        assert_eq!(papers[0].title, "An Algorithm for Optimal Partitioning of Data on an Interval");
        assert_eq!(papers[1].title, "Attention Is All You Need");
        assert_eq!(papers[1].authors[0], "Ashish Vaswani");
        assert_eq!(papers[1].cats, ["cs.CL", "cs.LG"]);
        assert_eq!((papers[1].ver, papers[1].date(), papers[1].updated_date()), (7, "2017-06-12", "2023-08-02"));
        assert_eq!(papers[1].comment.as_deref(), Some("15 pages, 5 figures"));
        assert!(net.degraded() && net.take_notes().iter().any(|n| n.contains("DataCite")));
        assert!(crate::pstore::get(&net, "1706.03762", false).is_none(), "substitute metadata must retain its provenance");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failing_batch_keeps_the_papers_of_earlier_batches() {
        let (dir, net) = test_net("partial", &["--via", "cache"]);
        let mut ids: Vec<String> = vec!["1706.03762".into(), "2401.15933".into()];
        ids.extend((1..IDS_BATCH).map(|i| format!("2401.{i:05}")));
        net.cache_put(&ids_url(&net, &ids[..IDS_BATCH]), Some(FIXTURE.as_bytes()));
        let papers = super::ids(&net, &ids).await.unwrap();
        assert_eq!(papers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["1706.03762", "2401.15933"]);
        assert!(net.take_notes().iter().any(|n| n.contains("1 id(s) unresolved")));
        assert!(super::ids(&net, &["2402.00001".to_string()]).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_later_page_outage_keeps_the_matches_found_so_far() {
        let (dir, net) = test_net("pages", &["--via", "cache"]);
        let a = args(&["-c", "cs.CL", "--sort", "new", "-n", "5", "--scan", "200"]);
        let q = search_query(&a, &categories(&a, "cat").unwrap(), &TextRules::default()).unwrap();
        // a full first page (PAGE_SIZE rows) makes the search ask for page 2, which is not cached
        let first: Value = serde_json::from_str(FIXTURE).unwrap();
        let rows = first["data"].as_array().unwrap().clone();
        let page: Vec<Value> = rows.iter().cycle().take(PAGE_SIZE).cloned().collect();
        let body = serde_json::json!({"data": page, "meta": {"total": 500}}).to_string();
        net.cache_put(&search_url(&net, q.as_deref(), "-created", 1), Some(body.as_bytes()));
        let found = search(&net, &a).await.unwrap();
        assert_eq!(found.papers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["1706.03762", "1501.06587"]);
        assert!(net.take_notes().iter().any(|n| n.contains("page 2 unavailable")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_datacite_outage_falls_back_to_the_stored_paper_even_with_fresh() {
        let (dir, net) = test_net("stale", &["--via", "dc", "--fresh"]);
        cooling(&dir, "api.datacite.org");
        crate::pstore::put(&net, &Paper { id: "1706.03762".into(), title: "Attention Is All You Need".into(), ..Paper::default() });
        let ids = vec!["1706.03762".to_string()];
        let papers = crate::engine::fetch_ids(&net, &ids).await.unwrap();
        assert_eq!(papers.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["Attention Is All You Need"]);
        assert!(net.take_notes().iter().any(|n| n.contains("stale cached metadata")));
        assert!(crate::engine::fetch_ids(&net, &["2401.15933".to_string()]).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cached_datacite_lookup_works_offline() {
        let (dir, net) = test_net("offline", &["--via", "cache"]);
        let ids = vec!["1706.03762".to_string()];
        net.cache_put(&ids_url(&net, &ids), Some(FIXTURE.as_bytes()));
        let papers = crate::engine::fetch_ids(&net, &ids).await.unwrap();
        assert_eq!(papers.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["Attention Is All You Need"]);
        assert!(net.degraded());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn exact_datacite_update_dates_can_order_paper_lookups() {
        let (dir, net) = test_net("sort-updates", &["--via", "dc"]);
        let ids = vec!["1706.03762".to_string(), "2401.15933".to_string()];
        net.cache_put(&ids_url(&net, &ids), Some(FIXTURE.as_bytes()));
        let a = args(&["1706.03762", "2401.15933", "--sort", "upd", "--fmt", "json", "--fields", "id,u"]);
        let result = crate::cmd::get(&net, &a, None).await.unwrap();
        assert_eq!(result.text, "[{\"id\":\"2401.15933\",\"u\":\"2024-02-20\"},{\"id\":\"1706.03762\",\"u\":\"2023-08-02\"}]");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn category_and_date_search_recovers_from_an_arxiv_outage() {
        let (dir, net) = test_net("search", &[]);
        cooling(&dir, "api");
        let a = args(&["-c", "math.CO", "--since", "2024-01-15", "--until", "2024-01-31", "--sort", "rel", "-n", "2"]);
        let q = search_query(&a, &categories(&a, "cat").unwrap(), &TextRules::default()).unwrap();
        net.cache_put(&search_url(&net, q.as_deref(), "relevance", 1), Some(FIXTURE.as_bytes()));
        let found = crate::engine::search(&net, &a).await.unwrap();
        assert_eq!(found.papers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["2401.15933"]);
        assert_eq!(found.papers[0].date(), "2024-01-29");
        assert_eq!(found.total, None);
        assert!(net.degraded() && net.take_notes().iter().any(|n| n.contains("DataCite")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unsupported_filters_fail_before_a_request() {
        let (dir, net) = test_net("unsupported", &["--via", "dc"]);
        let err = search(&net, &args(&["graph", "--preprint"])).await.err().unwrap();
        assert!(err.contains("journal references"), "{err}");
        let err = search(&net, &args(&["graph", "--jn", "Nature"])).await.err().unwrap();
        assert!(err.contains("journal references"), "{err}");
        let err = search(&net, &args(&["graph", "--tag", "llm"])).await.err().unwrap();
        assert!(err.contains("cannot safely apply --tag"), "{err}");
        let err = search(&net, &args(&["graph", "--co", "a OR b"])).await.err().unwrap();
        assert!(err.contains("plain words"), "{err}");
        let err = search(&net, &args(&["graph", "--inst", "MIT"])).await.err().unwrap();
        assert!(err.contains("institution"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Run `arx search` against the cached DataCite fixture with both primary sources cooling down.
    async fn found(name: &str, argv: &[&str]) -> (Vec<String>, Vec<String>) {
        let (dir, net) = test_net(name, &[]);
        cooling(&dir, "api");
        cooling(&dir, "api.openalex.org");
        let a = args(argv);
        let q = search_query(&a, &categories(&a, "cat").unwrap(), &TextRules::parse(&a).unwrap()).unwrap();
        net.cache_put(&search_url(&net, q.as_deref(), "-created", 1), Some(FIXTURE.as_bytes()));
        let result = crate::engine::search(&net, &a).await.unwrap();
        let ids = result.papers.iter().map(|p| p.id.clone()).collect();
        let notes = net.take_notes();
        let _ = std::fs::remove_dir_all(dir);
        (ids, notes)
    }

    #[test]
    fn journal_doi_comment_and_msc_come_from_the_record() {
        let items: Value = serde_json::from_str(FIXTURE).unwrap();
        let by_id = |id: &str| items["data"].as_array().unwrap().iter().filter_map(paper).find(|p| p.id == id).unwrap();
        let (algo, bruhat, attention) = (by_id("math/0309285"), by_id("2401.15933"), by_id("1706.03762"));
        assert_eq!(algo.doi.as_deref(), Some("10.1109/lsp.2001.838216"));
        assert_eq!((bruhat.doi, attention.doi), (None, None));
        assert_eq!(bruhat.msc, ["20F55", "14M15", "15B48"]);
        assert_eq!((algo.primary(), algo.enriched & 2), ("math.NA", 2));
        assert_eq!(attention.comment.as_deref(), Some("15 pages, 5 figures"));
    }

    #[tokio::test]
    async fn arxiv_only_filters_run_on_datacite_metadata() {
        let all = ["-c", "cs.CL", "--sort", "new"];
        let with = |extra: &[&'static str]| all.iter().chain(extra).copied().collect::<Vec<&'static str>>();
        assert_eq!(found("cmt", &with(&["--cmt", "figures"])).await.0, ["1706.03762"]);
        assert_eq!(found("pages", &with(&["--pages", "10-20"])).await.0, ["1706.03762"]);
        assert_eq!(found("pcat", &with(&["--pcat", "cs.DL"])).await.0, ["1501.06587"]);
        assert_eq!(found("doi", &with(&["--doi"])).await.0, ["1501.06587"]);
        let (ids, notes) = found("published", &with(&["--published"])).await;
        assert_eq!(ids, ["1501.06587"]);
        assert!(notes.iter().any(|n| n.contains("journal references are unavailable")), "{notes:?}");
        assert_eq!(found("co", &with(&["--co", "\"15 pages\""])).await.0, ["1706.03762"]);
        assert_eq!(found("co-words", &with(&["--co", "15 pages"])).await.0, ["1706.03762"]);
        assert_eq!(found("abs", &with(&["--abs", "attention"])).await.0, ["1706.03762"]);
        assert_eq!(found("abs-spaces", &with(&["--abs", "\"sequence   transduction\""])).await.0, ["1706.03762"]);
        assert_eq!(found("abs-not-comment", &with(&["--abs", "\"15 pages\""])).await.0, Vec::<String>::new());
        assert_eq!(found("kw-not-comment", &with(&["--kw", "15 pages"])).await.0, Vec::<String>::new());
        assert_eq!(found("kw", &with(&["--kw", "attention,digital"])).await.0, ["1706.03762"]);
        assert_eq!(found("not-with-cat", &with(&["--not", "transformer"])).await.0, ["1501.06587"]);
        assert_eq!(found("msc", &["-c", "math.CO", "--msc", "20F", "--sort", "new"]).await.0, ["2401.15933"]);
    }

    #[test]
    fn date_bounds_narrow_the_query_by_id_range() {
        let query = |argv: &[&str]| search_query(&args(argv), &[], &TextRules::default()).unwrap();
        assert_eq!(query(&["--until", "1999"]).unwrap(), "publicationYear:[* TO 2000]");
        assert_eq!(query(&["--since", "2021-12-31"]).unwrap(), "doi:[10.48550/arxiv.2112 TO 10.48550/arxiv.9999.99999]");
        assert_eq!(query(&["--since", "2020", "--until", "2020"]).unwrap(), "doi:[10.48550/arxiv.2001 TO 10.48550/arxiv.2102.99999]");
        assert_eq!(query(&["--until", "2024-06"]).unwrap(), "(publicationYear:[* TO 2007] OR doi:[10.48550/arxiv.0704 TO 10.48550/arxiv.2408.99999])");
        assert_eq!(query(&["--since", "2005", "--until", "2010"]).unwrap(), "(publicationYear:[2005 TO 2007] OR doi:[10.48550/arxiv.0704 TO 10.48550/arxiv.1102.99999])");
        assert_eq!(query(&["--since", "2020", "--upd"]), None);
        assert_eq!(query(&["--since", "2017-06", "--until", "2017-06", "--upd"]).unwrap(), "(publicationYear:[* TO 2007] OR doi:[10.48550/arxiv.0704 TO 10.48550/arxiv.1708.99999])");
        assert_eq!(query(&["--since", "2017", "--until", "2100"]).unwrap(), "doi:[10.48550/arxiv.1701 TO 10.48550/arxiv.9999.99999]");
        assert_eq!(query(&["--until", "2099"]).unwrap(), "(publicationYear:[* TO 2007] OR doi:[10.48550/arxiv.0704 TO 10.48550/arxiv.9999.99999])");
        // a paper submitted in February 2024 can carry a 2404 id after a moderation hold
        assert_eq!(query(&["--since", "2024-02", "--until", "2024-02"]).unwrap(), "doi:[10.48550/arxiv.2402 TO 10.48550/arxiv.2404.99999]");
        assert_eq!(query(&["--since", "2024-11", "--until", "2024-12"]).unwrap(), "doi:[10.48550/arxiv.2411 TO 10.48550/arxiv.2502.99999]");
        assert!(search_query(&args(&["--ti", "+"]), &[], &TextRules::default()).unwrap_err().contains("punctuation only"));
        assert!(query(&["x", "--since", "2020"]).unwrap().starts_with("x AND doi:["));
    }

    #[test]
    fn author_queries_keep_the_accented_surname_as_written() {
        assert_eq!(author_terms("Paul Erd\u{151}s"), ["\"Erd\u{151}s\"", "erdos", "e?dos", "er?os", "erd?s", "erdo?"]);
        assert_eq!(author_terms("Erd\u{151}s, Paul")[..2], ["\"Erd\u{151}s\"", "erdos"]);
        assert_eq!(author_terms("Terence Tao"), ["tao", "t?o", "ta?"]);
        assert_eq!(author_terms("Patrick O'Brien")[..2], ["\"O'Brien\"", "obrien"]);
        assert_eq!(author_terms("Patrick O\u{2019}Brien")[..2], ["\"O'Brien\"", "obrien"]);
        assert_eq!(author_terms("\u{5f20}\u{4f1f}"), ["\u{5f20}\u{4f1f}"]);
    }

    #[test]
    fn keyword_phrases_starting_with_an_operator_word_stay_literal() {
        let rules = TextRules::parse(&args(&["--kw", "NOT gates"])).unwrap();
        assert_eq!(rules.kw, [["not gates"]]);
        assert!(TextRules::parse(&args(&["--kw", "gat*"])).is_err());
        assert_eq!(TextRules::parse(&args(&["--kw", "SU(2) gauge theory", "--not", "a\"b"])).unwrap().kw, [["su(2) gauge theory"]]);
        assert_eq!(TextRules::parse(&args(&["--not", "a\"b"])).unwrap().not, ["a b"]);
    }

    #[test]
    fn literal_punctuation_never_becomes_query_syntax() {
        let query = |argv: &[&str]| search_query(&args(argv), &[], &TextRules::default()).unwrap().unwrap();
        assert_eq!(query(&["--ti", "BERT: Pre-training"]), "titles.title:(BERT AND Pre-training)");
        assert_eq!(query(&["BERT: \"a:b\" c/d"]), "BERT AND \"a:b\" AND c d");
        assert_eq!(query(&["--ti", "BERT + GPT"]), "titles.title:(BERT AND GPT)");
        assert_eq!(query(&["--ti", "eigenvalue -1"]), "titles.title:(eigenvalue AND 1)");
        assert_eq!(query(&["--ti", "a && b || c"]), "titles.title:(a AND b AND c)");
        assert_eq!(query(&["--ti", "(a OR b) c"]), "titles.title:(( a OR b ) AND c)");
    }

    #[test]
    fn a_withdrawn_revision_still_supplies_the_update_date() {
        let item: Value = serde_json::from_str(r#"{"id":"10.48550/arxiv.2404.00206","attributes":{"version":"2","dates":[{"dateType":"Submitted","dateInformation":"v1","date":"2024-03-30T10:00:00Z"},{"dateType":"Withdrawn","dateInformation":"v2","date":"2024-04-03T09:00:00Z"}]}}"#).unwrap();
        let p = paper(&item).unwrap();
        assert_eq!((p.date(), p.updated_date(), p.partial & (8 | 16)), ("2024-03-30", "2024-04-03", 0));
    }

    #[test]
    fn archive_wildcards_include_the_bare_legacy_archive_name() {
        let groups = categories(&args(&["-c", "astro-ph"]), "cat").unwrap();
        assert!(groups[0].iter().any(|c| c == "astro-ph"), "{groups:?}");
        assert!(groups[0].iter().any(|c| c == "astro-ph.CO"), "{groups:?}");
        let exact = categories(&args(&["-c", "astro-ph.CO"]), "cat").unwrap();
        assert_eq!(exact, [["astro-ph.CO"]]);
    }

    #[test]
    fn quoted_phrases_may_contain_parentheses_and_operator_words() {
        let r = TextRules::parse(&args(&["--abs", "\"SU(2) gauge theory\"", "--co", "\"AND\" pages"])).unwrap();
        assert_eq!(r.abs, ["su(2) gauge theory"]);
        assert_eq!(r.co, ["and", "pages"]);
        assert!(TextRules::parse(&args(&["--abs", "(a OR b)"])).is_err());
    }

    #[test]
    fn a_record_with_several_dois_claims_none_of_them() {
        // article plus erratum: no numbering scheme tells them apart, so none is attributed to the paper
        for dois in [["10.1140/epjc/s10052-026-16648-2", "10.1140/epjc/s10052-024-13242-2"], ["10.1103/physrevd.103.109901", "10.1103/physrevd.92.123002"], ["10.1007/jhep02(2024)225", "10.1007/jhep12(2023)192"]] {
            let related: Vec<Value> = dois.iter().map(|d| serde_json::json!({"relationType": "IsVersionOf", "relatedIdentifier": d, "relatedIdentifierType": "DOI"})).collect();
            let item = serde_json::json!({"id": "10.48550/arxiv.2401.17730", "attributes": {"relatedIdentifiers": related}});
            let p = paper(&item).unwrap();
            assert_eq!((p.doi.as_deref(), p.partial & 32), (None, 32), "{dois:?}");
            assert!(!p.is_published());
        }
        let single = serde_json::json!({"id": "10.48550/arxiv.2401.17730", "attributes": {"relatedIdentifiers": [{"relationType": "IsVersionOf", "relatedIdentifier": "10.1/x", "relatedIdentifierType": "DOI"}, {"relationType": "IsVersionOf", "relatedIdentifier": "10.1/x", "relatedIdentifierType": "DOI"}]}});
        assert_eq!(paper(&single).unwrap().doi.as_deref(), Some("10.1/x"));
    }

    #[test]
    fn real_world_record_quirks_are_normalised() {
        let item: Value = serde_json::from_str(r#"{"id":"10.48550/arxiv.2612.05617","attributes":{"titles":[{"title":"a --&gt; b &amp; c"}],"version":"2","subjects":[{"subject":"Primary 35K92. Secondary 35B50, 35R35","subjectScheme":"MSC"}],"dates":[{"dateType":"Submitted","dateInformation":"v1","date":"2026-12-03T10:00:00Z"},{"dateType":"Withdrawn","dateInformation":"v2; withdrawn by the authors","date":"2026-12-07T09:00:00Z"}]}}"#).unwrap();
        let p = paper(&item).unwrap();
        assert_eq!(p.title, "a --> b & c");
        assert_eq!(p.msc, ["35K92", "35B50", "35R35"]);
        assert_eq!((p.date(), p.updated_date(), p.partial & (8 | 16)), ("2026-12-03", "2026-12-07", 0));
    }

    #[test]
    fn msc_codes_are_extracted_from_primary_secondary_notation() {
        let item: Value = serde_json::from_str(r#"{"id":"10.48550/arxiv.2401.12345","attributes":{"subjects":[{"subject":"05C25 (Primary) 03C50 20B27 05E45 (Secondary)","subjectScheme":"MSC"},{"subject":"68-XX; 11A41; 03Exx; 05C; MSC 2020: 20F65","subjectScheme":"msc"}]}}"#).unwrap();
        assert_eq!(paper(&item).unwrap().msc, ["05C25", "03C50", "20B27", "05E45", "68-XX", "11A41", "03Exx", "05C", "20F65"]);
    }

    #[test]
    fn missing_versions_use_month_precision_and_mark_update_unknown() {
        let item: Value = serde_json::from_str(r#"{"id":"10.48550/arxiv.2401.12345","attributes":{"titles":[{"title":"Example"}],"version":"2","dates":[{"dateType":"Submitted","dateInformation":"v2","date":"2024-02-03T00:00:00Z"}]}}"#).unwrap();
        let p = paper(&item).unwrap();
        assert_eq!((p.date(), p.updated_date(), p.ver, p.partial & (8 | 16)), ("2024-01-01", "2024-02-03", 2, 8));
        let item: Value = serde_json::from_str(r#"{"id":"10.48550/arxiv.2401.12345","attributes":{"version":"2","dates":[{"dateType":"Submitted","dateInformation":"v1","date":"2024-01-13T00:00:00Z"}]}}"#).unwrap();
        let p = paper(&item).unwrap();
        assert_eq!((p.date(), p.updated_date(), p.partial & (8 | 16)), ("2024-01-13", "2024-01-13", 16));
    }
}
