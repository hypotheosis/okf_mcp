//! Ranked full-text search within one catalog snapshot.
//!
//! Query and indexed text are normalized alike: lowercased, split on
//! non-alphanumeric characters (so `foo-bar` is two words), with a possessive
//! `'s` (or another English clitic such as `'re`) dropped and every word
//! stemmed with the English Snowball stemmer. Stopwords are dropped from the
//! query only; they are reported back, never silently lost.
//!
//! A concept matches a content term when the stemmed term occurs (as a
//! substring) in at least one of its fields. Fields, best first: title or
//! alias, tag, description, body, path words. The tier is the best field
//! holding the whole query (stems joined by one space), else 5 plus the best
//! field holding any term.
//!
//! The search is AND-first: concepts matching every content term come first.
//! When they fill fewer than `limit` slots, concepts matching at least half of
//! the content terms fill the rest, ranked by coverage and then tier, and the
//! outcome is flagged as partial (at least one hit is partial). A full match
//! always ranks above every partial one, deprecated or not. Every
//! hit says how well it matched ([`SearchHit::match_summary`]), and an empty
//! answer says which kind of miss it was ([`SearchOutcome::miss`]).
//! Deprecated concepts sort after the rest; ties break by path.
//!
//! `okf.py` has no search command, so there is nothing to keep parity with:
//! the rules above and this module's tests are the specification.
//! [`search_catalogs`] (behind the `search` tool) scans every catalog and
//! merges by [`SearchRank`], then catalog order, then path.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

// `rayon::prelude` brings `par_iter` into scope (trait methods are only
// callable when the trait is imported).
use rayon::prelude::*;
use rust_stemmers::{Algorithm, Stemmer};

use crate::closed_set;
use crate::okf::caller::Caller;
use serde::Serialize;

use crate::okf::markdown::split_frontmatter;
use crate::okf::pystr::py_strip;
use crate::okf::snapshot::{Snapshot, SnapshotDoc};
use crate::okf::yaml::Value;
use crate::render::{block_text, excerpt};

/// Snippets are cut to this many characters.
const SNIPPET_LEN: usize = 160;

/// A concept must match at least this share of the content terms to be a
/// partial match (checked as `2 * matched >= terms`).
const COVERAGE_FLOOR_DENOMINATOR: usize = 2;

/// English stopwords, dropped from the query (sorted, for `binary_search`).
const STOPWORDS: &[&str] = &[
    "a", "about", "am", "an", "and", "any", "are", "as", "at", "be", "been", "but", "by", "can",
    "could", "did", "do", "does", "for", "from", "had", "has", "have", "he", "her", "his", "how",
    "i", "if", "in", "into", "is", "it", "its", "me", "my", "no", "not", "of", "on", "or", "our",
    "she", "so", "than", "that", "the", "their", "them", "then", "there", "these", "they", "this",
    "to", "us", "was", "we", "were", "what", "when", "where", "which", "who", "whom", "whose",
    "why", "will", "with", "would", "you", "your",
];

/// Contraction endings (the part after an apostrophe) dropped from words:
/// `sam's` is `sam`, `don't` is `don`.
const CLITICS: &[&str] = &["d", "ll", "m", "re", "s", "t", "ve"];

/// The ranked fields. The discriminants are the tiers (`field as u8`), and
/// the derived `Ord` follows declaration order, so `Names` is the best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Names = 0,
    Tags = 1,
    Description = 2,
    Body = 3,
    /// The concept's path words: a path-only match never outranks content.
    Path = 4,
}

// Every field, best first: the list's order is the tiers' order.
closed_set!(Field: Names, Tags, Description, Body, Path);

impl Field {
    /// Added to the tier when only single terms (not the whole query) match.
    const TERM_TIER_OFFSET: u8 = Field::COUNT as u8;
}

/// Splits `text` into lowercased words: runs of alphanumeric characters,
/// minus a possessive or contraction ending after an apostrophe.
///
/// # Arguments
/// * `text` - any text.
///
/// # Returns
/// The words, in order, not stemmed.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element scanner called in a hot loop (parser or analysis)"
    )
)]
fn words(text: &str) -> Vec<String> {
    let lowered = text.to_lowercase();
    let mut found = Vec::new();
    let mut word = String::new();
    // The separator just before the current word was one apostrophe that
    // directly followed a word, so the word may be a clitic ending.
    let mut after_apostrophe = false;
    let mut clitic_candidate = false;
    // The extra space flushes the last word.
    for c in lowered.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() {
            if word.is_empty() {
                clitic_candidate = after_apostrophe;
            }
            after_apostrophe = false;
            word.push(c);
            continue;
        }
        let ended_word = !word.is_empty();
        if ended_word && !(clitic_candidate && CLITICS.contains(&word.as_str())) {
            found.push(std::mem::take(&mut word));
        }
        word.clear();
        after_apostrophe = ended_word && (c == '\'' || c == '\u{2019}');
    }
    found
}

/// The stems of `text`'s words joined by one space: how indexed text is kept
/// and how a phrase is looked up.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element helper called in a hot loop (parser or analysis)"
    )
)]
fn normalized(stemmer: &Stemmer, text: &str) -> String {
    let stems: Vec<_> = words(text)
        .iter()
        .map(|word| stemmer.stem(word).into_owned())
        .collect();
    stems.join(" ")
}

/// A concept's search fields, built once per snapshot: free-text fields are
/// normalized (see the module docs), filter fields are only lowercased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFields {
    /// Normalized title and aliases.
    names: Vec<String>,
    /// Lowercased whole tags, for the `tags` filter.
    tags: Vec<String>,
    /// The normalized tags, for free text.
    tag_text: Vec<String>,
    description: String,
    body: String,
    /// The normalized words of the path, without `.md`.
    path: String,
    concept_type: String,
    /// `status`, or `stable` when it is missing, empty or not a string.
    status: String,
}

impl SearchFields {
    /// Builds the fields from a parsed concept.
    ///
    /// # Arguments
    /// * `doc` - the concept; its title and aliases must already be set.
    ///
    /// # Returns
    /// The fields. Non-string `type`, `description` and `status` count as
    /// empty; a scalar `tags` counts as a one-item list.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn of(doc: &SnapshotDoc) -> Self {
        let stemmer = Stemmer::create(Algorithm::English);
        let data = doc.frontmatter().data();
        // A closure (Python lambda) capturing `data`; `unwrap_or_default` on
        // an `Option<&str>` gives `""` for a missing key.
        let raw = |key: &str| {
            data.and_then(|d| d.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        let tags: Vec<String> = match data.and_then(|d| d.get("tags")) {
            Some(Value::Seq(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_lowercase)
                .collect(),
            Some(Value::Str(tag)) => vec![tag.to_lowercase()],
            Some(Value::Null | Value::Map(_)) | None => Vec::new(),
        };
        let tag_text = tags.iter().map(|tag| normalized(&stemmer, tag)).collect();
        // `Option::into_iter` yields zero or one item, so the title (if any)
        // and the aliases chain into one list.
        let names = doc
            .title()
            .into_iter()
            .chain(doc.aliases().iter().map(String::as_str))
            .map(|name| normalized(&stemmer, name))
            .collect();
        let status = raw("status").to_lowercase();
        let path = doc.path();
        Self {
            names,
            tags,
            tag_text,
            description: normalized(&stemmer, raw("description")),
            body: normalized(&stemmer, split_frontmatter(doc.text()).1),
            path: normalized(&stemmer, path.strip_suffix(".md").unwrap_or(path)),
            concept_type: raw("type").to_lowercase(),
            status: if status.is_empty() {
                "stable".to_string()
            } else {
                status
            },
        }
    }

    /// Does `field` contain the normalized `needle`?
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
        )
    )]
    fn contains(&self, field: Field, needle: &str) -> bool {
        match field {
            Field::Names => self.names.iter().any(|n| n.contains(needle)),
            Field::Tags => self.tag_text.iter().any(|t| t.contains(needle)),
            Field::Description => self.description.contains(needle),
            Field::Body => self.body.contains(needle),
            Field::Path => self.path.contains(needle),
        }
    }

    /// The best field containing `needle`, or `None` if none does.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
        )
    )]
    fn best_field(&self, needle: &str) -> Option<Field> {
        Field::ALL
            .into_iter()
            .find(|&field| self.contains(field, needle))
    }
}

/// A search request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// Free text; empty (or only whitespace) matches every concept that
    /// passes the filters.
    pub text: String,
    /// Only concepts of this `type` (case-insensitive).
    pub concept_type: Option<String>,
    /// Only concepts carrying every one of these tags (case-insensitive,
    /// whole tags).
    pub tags: Vec<String>,
    /// Only concepts with this `status` (case-insensitive; missing counts as
    /// `stable`).
    pub status: Option<String>,
    /// At most this many hits.
    pub limit: usize,
    /// Also make each hit's [`SearchHit::snippet_text`] (the web API's
    /// reader asks for it; the MCP tool does not).
    pub plain_snippets: bool,
}

impl SearchQuery {
    /// A query for `text` with no filters and the design's default limit (20).
    ///
    /// # Arguments
    /// * `text` - the free text.
    ///
    /// # Returns
    /// The query; set the public fields to add filters or change the limit.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            concept_type: None,
            tags: Vec::new(),
            status: None,
            limit: 20,
            plain_snippets: false,
        }
    }

    /// Does the query restrict by type, tags or status?
    #[tracing::instrument(level = "trace", skip_all)]
    fn has_filters(&self) -> bool {
        self.concept_type.is_some() || !self.tags.is_empty() || self.status.is_some()
    }
}

/// How a hit ranks. The derived `Ord` compares fields in declaration order,
/// so it sorts best first: non-deprecated before deprecated, then fuller
/// coverage, then by tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SearchRank {
    /// Deprecated concepts sort after all others (`false < true`).
    pub deprecated: bool,
    /// How many content terms the concept lacks (0 for a full match).
    pub unmatched: usize,
    /// 0-4 for the field holding the whole query, 5-9 for the best field
    /// holding a term (0 = names, 1 = tags, 2 = description, 3 = body,
    /// 4 = path).
    pub tier: u8,
}

/// One result.
// `JsonSchema` gives the `search` tool its output schema; the skipped `rank`
// is left out of it, as it is out of the JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SearchHit {
    /// `/`-prefixed concept path.
    pub path: String,
    /// How well the concept matched, always present: `3/3` for a full match
    /// of three content terms, `2/3, unmatched: called` when one is missing
    /// (a partial match), `no terms` for a query with no text.
    // `r#match` would be the raw identifier for the keyword; a plain name
    // with a serde rename is easier to read.
    #[serde(rename = "match")]
    pub match_summary: String,
    /// The concept's title.
    pub title: Option<String>,
    /// Its description, as written.
    pub description: Option<String>,
    /// The first body line holding the whole query, else the first holding
    /// any term, stripped and cut to 160 characters; `None` for an empty
    /// query or when no body line matches.
    pub snippet: Option<String>,
    /// The snippet's text without markdown syntax, with `plain_snippets`:
    /// the text of the block holding the snippet's line, from that line on,
    /// cut to 160 characters with an ellipsis. Not serialized:
    /// the web API copies it into its own answer.
    #[serde(skip)]
    pub snippet_text: Option<String>,
    /// Lines in the concept's whole file, frontmatter included: about what
    /// a `get_concept` or `read_document` of it puts in context. A last line
    /// without a trailing newline counts; an empty file has 0.
    pub lines: usize,
    /// Characters (Unicode code points, not bytes) in the whole file,
    /// frontmatter included, counted with `\r\n` line endings read as `\n`.
    pub chars: usize,
    /// The ranking key ([`search_catalogs`] merges catalogs by it); not
    /// serialized.
    #[serde(skip)]
    pub rank: SearchRank,
}

/// One content term of the query.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    /// The lowercased word as written (shown in `match` and `miss` lines).
    word: String,
    /// Its stem, what the fields are searched for.
    stem: String,
}

/// The query, normalized once.
struct Prepared {
    /// Content terms, one per distinct stem, in query order.
    terms: Vec<Term>,
    /// The stems joined by one space.
    phrase: String,
    /// Stopwords dropped from the query, each once.
    ignored: Vec<String>,
}

impl Prepared {
    /// Normalizes the query text. When every word is a stopword, they all
    /// count as content terms (nothing is ignored), so a query such as `the`
    /// still finds something.
    #[tracing::instrument(level = "trace", skip_all)]
    fn new(text: &str) -> Self {
        let stemmer = Stemmer::create(Algorithm::English);
        let all = words(text);
        let is_stopword = |word: &String| STOPWORDS.binary_search(&word.as_str()).is_ok();
        let only_stopwords = all.iter().all(is_stopword);
        let mut terms: Vec<Term> = Vec::new();
        let mut ignored: Vec<String> = Vec::new();
        for word in all {
            if !only_stopwords && is_stopword(&word) {
                if !ignored.contains(&word) {
                    ignored.push(word);
                }
                continue;
            }
            let stem = stemmer.stem(&word).into_owned();
            if !terms.iter().any(|term| term.stem == stem) {
                terms.push(Term { word, stem });
            }
        }
        let phrase = terms
            .iter()
            .map(|term| term.stem.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            terms,
            phrase,
            ignored,
        }
    }
}

/// A search's answer over one or several catalogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// At most `limit` hits, best first.
    pub hits: Vec<CatalogHit>,
    /// At least one hit is a partial match (it lacks a content term); its
    /// `match` line names what is missing.
    pub partial: bool,
    /// Stopwords dropped from the query.
    pub ignored_terms: Vec<String>,
    /// With no hits, which kind of miss it was.
    pub miss: Option<String>,
    /// With a miss and at least one content term: for each term (as the
    /// query wrote it), how many concepts passing the filters contain it,
    /// summed over the catalogs searched. 0 means it occurs nowhere.
    pub term_hits: Option<BTreeMap<String, usize>>,
    /// How many concepts matched before the cut at `limit`; `Some` only
    /// when the cut dropped some.
    pub total: Option<usize>,
}

/// A concept that matched at least one content term.
struct Candidate<'a> {
    rank: SearchRank,
    /// The concept's catalog, as an index into the searched list.
    catalog: usize,
    doc: &'a SnapshotDoc,
    fields: &'a SearchFields,
    /// How many content terms matched.
    matched: usize,
}

impl Candidate<'_> {
    /// Candidates sort best first: every full match before any partial one,
    /// then by rank, catalog order and path.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element comparator called in a hot loop (sorting candidates)"
        )
    )]
    fn order(&self, other: &Self) -> Ordering {
        (self.rank.unmatched != 0)
            .cmp(&(other.rank.unmatched != 0))
            .then(self.rank.cmp(&other.rank))
            .then(self.catalog.cmp(&other.catalog))
            .then_with(|| self.doc.path().cmp(other.doc.path()))
    }
}

/// Searches the concepts of one snapshot.
///
/// # Arguments
/// * `snapshot` - the catalog.
/// * `query` - text, filters and limit.
///
/// # Returns
/// At most `query.limit` hits, best first ([`SearchRank`], then path).
#[tracing::instrument(level = "debug", skip_all)]
pub fn search(snapshot: &Snapshot, query: &SearchQuery) -> Vec<SearchHit> {
    search_catalogs(&[("", snapshot)], query)
        .hits
        .into_iter()
        .map(|catalog_hit| catalog_hit.hit)
        .collect()
}

/// One hit of a search across catalogs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogHit {
    /// The catalog holding the concept.
    pub catalog: String,
    /// The hit; `flatten` writes its fields beside `catalog` in the JSON
    /// (and in the schema), rather than nested under a `hit` key.
    #[serde(flatten)]
    pub hit: SearchHit,
}

/// Scans one catalog: every concept passing the filters that matches at
/// least one content term (every concept, for a query with no terms).
#[tracing::instrument(level = "trace", skip_all)]
fn scan<'a>(
    catalog: usize,
    snapshot: &'a Snapshot,
    query: &SearchQuery,
    prepared: &Prepared,
) -> Vec<Candidate<'a>> {
    let wanted_tags: Vec<String> = query.tags.iter().map(|t| t.to_lowercase()).collect();
    let wanted_type = query.concept_type.as_deref().map(str::to_lowercase);
    let wanted_status = query.status.as_deref().map(str::to_lowercase);
    // Matching is independent per document, so it runs in parallel; the
    // `?` inside `filter_map`'s closure returns `None` (skip) early.
    // `map_init` re-enters the caller's span on each worker (see `okf::caller`);
    // `flatten` then drops the `None`s that `filter_map` would have dropped.
    let caller = Caller::capture();
    snapshot
        .docs()
        .par_iter()
        .map_init(
            || caller.enter(),
            |_entered, doc| {
                let fields = doc.search_fields()?;
                let filtered_out = wanted_type
                    .as_ref()
                    .is_some_and(|t| *t != fields.concept_type)
                    || wanted_status.as_ref().is_some_and(|s| *s != fields.status)
                    || !wanted_tags.iter().all(|t| fields.tags.contains(t));
                if filtered_out {
                    return None;
                }
                let (matched, tier) = evaluate(fields, prepared)?;
                Some(Candidate {
                    rank: SearchRank {
                        deprecated: fields.status == "deprecated",
                        unmatched: prepared.terms.len() - matched,
                        tier,
                    },
                    catalog,
                    doc,
                    fields,
                    matched,
                })
            },
        )
        .flatten()
        .collect()
}

/// Searches several catalogs and merges the hits: every full match first,
/// then partial matches (at least half the terms) fill the slots left under
/// the limit; within each group best [`SearchRank`] first, then catalog
/// order, then path.
///
/// # Arguments
/// * `catalogs` - `(name, snapshot)` pairs, in the selection's order.
/// * `query` - text, filters and limit.
///
/// # Returns
/// At most `query.limit` hits, with what the reader needs to judge them (see
/// [`SearchOutcome`]). A zero limit returns nothing and no miss line.
#[tracing::instrument(level = "debug", skip_all)]
pub fn search_catalogs(catalogs: &[(&str, &Snapshot)], query: &SearchQuery) -> SearchOutcome {
    let prepared = Prepared::new(&query.text);
    let mut outcome = SearchOutcome {
        hits: Vec::new(),
        partial: false,
        ignored_terms: prepared.ignored.clone(),
        miss: None,
        term_hits: None,
        total: None,
    };
    if query.limit == 0 {
        return outcome;
    }
    // Each scan already runs across its documents with rayon.
    let mut candidates: Vec<Candidate> = catalogs
        .iter()
        .enumerate()
        .flat_map(|(order, (_, snapshot))| scan(order, snapshot, query, &prepared))
        .collect();
    let term_count = prepared.terms.len();
    // A partial match needs at least half the content terms.
    let (mut kept, below_floor): (Vec<_>, Vec<_>) = candidates
        .drain(..)
        .partition(|c| COVERAGE_FLOOR_DENOMINATOR * c.matched >= term_count);
    if kept.is_empty() {
        outcome.miss = Some(miss_line(catalogs, query, &prepared, &below_floor));
        // With no catalog searched there is nothing to count.
        if !catalogs.is_empty() {
            outcome.term_hits = term_hits(&prepared, &below_floor);
        }
        return outcome;
    }
    let total = kept.len();
    // Only the best `limit` need sorting: partition around the cut first
    // (average O(n)), then sort the kept `limit` items.
    if total > query.limit {
        kept.select_nth_unstable_by(query.limit - 1, Candidate::order);
        kept.truncate(query.limit);
        outcome.total = Some(total);
    }
    // (catalog order, path) is unique, so the order is total and an
    // unstable sort is exact.
    kept.sort_unstable_by(Candidate::order);
    outcome.partial = kept.iter().any(|c| c.matched < term_count);
    outcome.hits = kept
        .into_iter()
        .map(|c| CatalogHit {
            catalog: catalogs[c.catalog].0.to_string(),
            hit: hit(&c, &prepared, query.plain_snippets),
        })
        .collect();
    outcome
}

/// How many of the candidates contain each content term. Every concept
/// holding a term is a candidate, so a term no candidate holds occurs in
/// no concept passing the filters.
///
/// # Returns
/// `None` for a query with no content terms.
#[tracing::instrument(level = "trace", skip_all)]
fn term_hits(prepared: &Prepared, candidates: &[Candidate]) -> Option<BTreeMap<String, usize>> {
    if prepared.terms.is_empty() {
        return None;
    }
    Some(
        prepared
            .terms
            .iter()
            .map(|term| {
                let concepts = candidates
                    .iter()
                    .filter(|c| c.fields.best_field(&term.stem).is_some())
                    .count();
                (term.word.clone(), concepts)
            })
            .collect(),
    )
}

/// The `miss` line for an answer with no hits.
#[tracing::instrument(level = "trace", skip_all)]
fn miss_line(
    catalogs: &[(&str, &Snapshot)],
    query: &SearchQuery,
    prepared: &Prepared,
    below_floor: &[Candidate],
) -> String {
    let Some(closest) = below_floor
        .iter()
        .min_by(|a, b| b.matched.cmp(&a.matched).then_with(|| a.order(b)))
    else {
        if prepared.terms.is_empty() {
            return "no concept passes the filters".to_string();
        }
        let words: Vec<&str> = prepared.terms.iter().map(|t| t.word.as_str()).collect();
        let scope = if query.has_filters() {
            " among the concepts passing the filters"
        } else {
            ""
        };
        return format!("no concept contains any of: {}{scope}", words.join(", "));
    };
    let (matched, unmatched): (Vec<&str>, Vec<&str>) = prepared
        .terms
        .iter()
        .map(|term| {
            (
                term.word.as_str(),
                closest.fields.best_field(&term.stem).is_some(),
            )
        })
        .fold(
            (Vec::new(), Vec::new()),
            |(mut hit, mut miss), (word, found)| {
                if found {
                    hit.push(word)
                } else {
                    miss.push(word)
                }
                (hit, miss)
            },
        );
    let catalog = if catalogs.len() > 1 {
        format!(" in catalog {}", catalogs[closest.catalog].0)
    } else {
        String::new()
    };
    format!(
        "nothing reached half coverage; closest: /{} {}/{} (matched: {}; unmatched: {}){catalog}",
        closest.doc.path(),
        closest.matched,
        prepared.terms.len(),
        matched.join(", "),
        unmatched.join(", ")
    )
}

/// What a `sources` entry must match to count as citing a source
/// (issue #761). It knows nothing of the `cited_by` tool's arguments, so a
/// `sources` filter on `search` can build one from its own.
///
/// `id` matches case-insensitively and `resource` case-sensitively, both
/// exactly (no substring). With both set, one entry must match both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMatch {
    /// The entry's `id`, lowercased; `None` leaves the id unconstrained.
    id: Option<String>,
    /// The entry's `resource`, as given; `None` leaves it unconstrained.
    resource: Option<String>,
}

impl SourceMatch {
    /// Builds a matcher.
    ///
    /// # Arguments
    /// * `id` - the entry id to match, case-insensitively.
    /// * `resource` - the resource to match, exactly.
    ///
    /// # Returns
    /// The matcher, or `None` when neither is given (it would match every
    /// entry).
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(id: Option<&str>, resource: Option<&str>) -> Option<Self> {
        if id.is_none() && resource.is_none() {
            return None;
        }
        Some(Self {
            id: id.map(str::to_lowercase),
            resource: resource.map(str::to_string),
        })
    }

    /// The entry this `sources` item is, if it matches.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
        )
    )]
    fn entry(&self, item: &Value) -> Option<CitedEntry> {
        let Value::Map(map) = item else { return None };
        let text = |key: &str| map.get(key).and_then(Value::as_str);
        let id = text("id");
        let resource = text("resource");
        let id_matches = self
            .id
            .as_ref()
            .is_none_or(|wanted| id.is_some_and(|id| id.to_lowercase() == *wanted));
        let resource_matches = self
            .resource
            .as_ref()
            .is_none_or(|wanted| resource == Some(wanted.as_str()));
        (id_matches && resource_matches).then(|| CitedEntry {
            id: id.map(str::to_string),
            resource: resource.map(str::to_string),
            title: text("title").map(str::to_string),
            author: text("author").map(str::to_string),
        })
    }
}

/// One `sources` entry that matched, as a hit shows it. A `search` hit could
/// carry a list of these as an optional field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CitedEntry {
    /// The entry's id, unique within its concept.
    pub id: Option<String>,
    /// What was consulted: a URI, a path or a description.
    pub resource: Option<String>,
    /// The entry's title, if it has one.
    pub title: Option<String>,
    /// The entry's author, if it has one.
    pub author: Option<String>,
}

/// The concepts of a snapshot that cite a source.
///
/// # Arguments
/// * `snapshot` - the catalog.
/// * `wanted` - what an entry must match.
///
/// # Returns
/// Each citing concept's path with its matching entries (at least one), in
/// snapshot order; a caller that needs a fixed order sorts by path. A
/// concept whose `sources` is not a list cites nothing.
#[tracing::instrument(level = "debug", skip_all)]
pub fn cites<'a>(
    snapshot: &'a Snapshot,
    wanted: &'a SourceMatch,
) -> impl Iterator<Item = (&'a str, Vec<CitedEntry>)> + 'a {
    snapshot.concepts().filter_map(move |doc| {
        let Some(Value::Seq(items)) = doc.frontmatter().data().and_then(|d| d.get("sources"))
        else {
            return None;
        };
        let matched: Vec<CitedEntry> = items.iter().filter_map(|item| wanted.entry(item)).collect();
        (!matched.is_empty()).then(|| (doc.path(), matched))
    })
}

/// How many content terms occur in the concept, and the tier; `None` when
/// none does (a query with no terms matches everything at tier 0).
#[tracing::instrument(level = "trace", skip_all)]
fn evaluate(fields: &SearchFields, query: &Prepared) -> Option<(usize, u8)> {
    if query.terms.is_empty() {
        return Some((0, 0));
    }
    let mut matched = 0;
    // The best field holding any term is the best of each term's best field.
    let mut best_term: Option<Field> = None;
    for term in &query.terms {
        if let Some(field) = fields.best_field(&term.stem) {
            matched += 1;
            best_term = Some(best_term.map_or(field, |best| best.min(field)));
        }
    }
    let best_term = best_term?;
    // Only a full match can hold the phrase. A one-term phrase is the term
    // itself.
    if matched < query.terms.len() {
        return Some((matched, Field::TERM_TIER_OFFSET + best_term as u8));
    }
    if query.terms.len() == 1 {
        return Some((matched, best_term as u8));
    }
    // A field holding the phrase holds every term, so no field better than
    // `best_term` can hold it: start the phrase search there.
    // The path is never a phrase tier: a path-only match must rank below
    // every content match, scattered terms included.
    let phrase_field = Field::ALL[best_term as usize..]
        .iter()
        .filter(|&&field| field != Field::Path)
        .find(|&&field| fields.contains(field, &query.phrase));
    let tier = phrase_field.map_or(Field::TERM_TIER_OFFSET + best_term as u8, |&field| {
        field as u8
    });
    Some((matched, tier))
}

/// The `match` text: `k/n`, plus the unmatched words for a partial match.
#[tracing::instrument(level = "trace", skip_all)]
fn match_summary(fields: &SearchFields, query: &Prepared) -> String {
    if query.terms.is_empty() {
        return "no terms".to_string();
    }
    let unmatched: Vec<&str> = query
        .terms
        .iter()
        .filter(|term| fields.best_field(&term.stem).is_none())
        .map(|term| term.word.as_str())
        .collect();
    let total = query.terms.len();
    let ratio = format!("{}/{total}", total - unmatched.len());
    if unmatched.is_empty() {
        ratio
    } else {
        format!("{ratio}, unmatched: {}", unmatched.join(", "))
    }
}

/// Builds the result for a ranked concept.
#[tracing::instrument(level = "trace", skip_all)]
fn hit(candidate: &Candidate, query: &Prepared, plain: bool) -> SearchHit {
    let (doc, fields) = (candidate.doc, candidate.fields);
    let description = doc
        .frontmatter()
        .data()
        .and_then(|d| d.get("description"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let text = doc.text();
    let body = split_frontmatter(text).1;
    let matched = matched_line(body, query);
    let snippet = matched.map(|(_, line)| cut(line));
    // `bool::then` runs the closure only when asked; `flatten` turns the
    // `Option<Option<_>>` into one. The line's byte range is `start` up to
    // its length (its `\n` excluded).
    let snippet_text = plain
        .then(|| matched.map(|(start, line)| block_text(body, start..start + line.len())))
        .flatten()
        .filter(|text| !text.is_empty())
        .map(|text| excerpt(&text, SNIPPET_LEN));
    SearchHit {
        path: format!("/{}", doc.path()),
        match_summary: match_summary(fields, query),
        title: doc.title().map(str::to_string),
        description,
        snippet,
        snippet_text,
        // Measured only for the (at most `limit`) hits, not every match.
        // `str::lines` splits on `\n` (and `\r\n`) and does not count an
        // empty piece after a final newline, as `wc -l` would not either.
        lines: text.lines().count(),
        chars: text.chars().count(),
        rank: candidate.rank,
    }
}

/// The first body line holding the phrase, else the first holding any term,
/// with the byte offset where it starts in `body`.
///
/// Each line is normalized on its own (only the hits' bodies are scanned),
/// and the offsets are `body`'s.
#[tracing::instrument(level = "trace", skip_all)]
fn matched_line<'a>(body: &'a str, query: &Prepared) -> Option<(usize, &'a str)> {
    if query.terms.is_empty() {
        return None;
    }
    let stemmer = Stemmer::create(Algorithm::English);
    let mut first_term_line = None;
    let mut start = 0;
    for line in body.split('\n') {
        let normal = normalized(&stemmer, line);
        if normal.contains(query.phrase.as_str()) {
            return Some((start, line));
        }
        if first_term_line.is_none() && query.terms.iter().any(|t| normal.contains(&t.stem)) {
            first_term_line = Some((start, line));
        }
        // The next line starts after this one and its `\n`.
        start += line.len() + 1;
    }
    first_term_line
}

/// A line stripped and cut to [`SNIPPET_LEN`] characters (not bytes).
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn cut(line: &str) -> String {
    let text = py_strip(line);
    // `char_indices().nth(n)` finds the byte offset of the n-th character, so
    // the cut never splits a multi-byte UTF-8 character.
    text.char_indices()
        .nth(SNIPPET_LEN)
        .map_or(text, |(end, _)| &text[..end])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okf::workspace::MemWorkspace;

    fn snapshot() -> Snapshot {
        Snapshot::build(&MemWorkspace::from_files([
            (
                "infra/time-server.md",
                "---\ntype: Service\ntitle: GPS time server\ndescription: Stratum 1 NTP.\n\
                 aliases: [NTP server]\ntags: [ntp, time]\n---\nServes time to the LAN.\n",
            ),
            (
                "infra/clock.md",
                "---\ntype: Host\ntitle: Wall clock\ndescription: Shows the time server's time.\n\
                 tags: [Time]\n---\nA clock.\n",
            ),
            (
                "infra/old-ntp.md",
                "---\ntype: Service\ntitle: Old NTP server\nstatus: deprecated\n---\nRetired.\n",
            ),
            (
                "notes/body.md",
                "---\ntype: Note\ntitle: Notes\n---\nfirst line\nWe asked the TIME SERVER twice.\n",
            ),
            ("index.md", "time server\n"),
        ]))
        .unwrap()
    }

    fn paths(hits: &[SearchHit]) -> Vec<&str> {
        hits.iter().map(|h| h.path.as_str()).collect()
    }

    #[test]
    fn ranks_by_field_then_deprecated_last() {
        // The phrase is in time-server's title (tier 0), clock's description
        // (tier 2) and body.md's body (tier 3); old-ntp has no "time" at all,
        // so it fills the last slot as a partial match.
        let hits = search(&snapshot(), &SearchQuery::new("time server"));
        assert_eq!(
            paths(&hits),
            [
                "/infra/time-server.md",
                "/infra/clock.md",
                "/notes/body.md",
                "/infra/old-ntp.md"
            ]
        );
        let tiers: Vec<u8> = hits.iter().map(|h| h.rank.tier).collect();
        assert_eq!(tiers[..3], [0, 2, 3]);
        assert_eq!(hits[3].match_summary, "1/2, unmatched: time");
        // Both match "ntp server" in a name (tier 0); the deprecated one sorts
        // last among the full matches, ahead of the partial ones.
        let hits = search(&snapshot(), &SearchQuery::new("ntp server"));
        assert_eq!(
            paths(&hits),
            [
                "/infra/time-server.md",
                "/infra/old-ntp.md",
                "/infra/clock.md",
                "/notes/body.md"
            ]
        );
        assert!(hits[1].rank.deprecated && hits[1].rank.tier == 0);
    }

    #[test]
    fn every_term_must_match_somewhere() {
        // "banana" matches nothing, so only half the terms are covered: the
        // partial floor lets "time" through, labelled.
        let partial = search(&snapshot(), &SearchQuery::new("time banana"));
        assert!(!partial.is_empty());
        assert!(partial
            .iter()
            .all(|h| h.match_summary == "1/2, unmatched: banana"));
        assert!(search(&snapshot(), &SearchQuery::new("banana")).is_empty());
        assert_eq!(
            paths(&search(&snapshot(), &SearchQuery::new("lan gps"))),
            ["/infra/time-server.md"]
        );
    }

    #[test]
    fn split_terms_rank_by_their_best_field_plus_five() {
        // "lan" is only in the body, "gps" in the title, the phrase nowhere.
        let hits = search(&snapshot(), &SearchQuery::new("lan gps"));
        assert_eq!(hits[0].rank.tier, 5);
        // "clock" is clock's title, "shows" its description: names win.
        let hits = search(&snapshot(), &SearchQuery::new("shows clock"));
        assert_eq!(paths(&hits), ["/infra/clock.md"]);
        assert_eq!(hits[0].rank.tier, 5);
        // One term is its own phrase, so it ranks in 0-3.
        let hits = search(&snapshot(), &SearchQuery::new("RETIRED"));
        assert_eq!(paths(&hits), ["/infra/old-ntp.md"]);
        assert_eq!(hits[0].rank.tier, 3);
    }

    #[test]
    fn every_tier_is_reachable() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([(
            "zeta.md",
            "---\ntitle: Alpha\ntags: [time sync]\ndescription: Keeps clocks right.\n---\n\
             Chrony runs here.\n",
        )]))
        .unwrap();
        let tier = |text: &str| search(&snapshot, &SearchQuery::new(text))[0].rank.tier;
        // The whole multi-word query inside one tag.
        assert_eq!(tier("time sync"), 1);
        // The phrase is nowhere; the best field holding a term decides.
        assert_eq!(tier("chrony alpha"), 5);
        assert_eq!(tier("chrony sync"), 6);
        assert_eq!(tier("chrony clocks"), 7);
        assert_eq!(tier("runs chrony"), 8);
        // A path word ranks below every content field.
        assert_eq!(tier("zeta"), 4);
    }

    #[test]
    fn snippets_show_the_first_matching_body_line() {
        let hits = search(&snapshot(), &SearchQuery::new("time server"));
        let body = hits.iter().find(|h| h.path == "/notes/body.md").unwrap();
        assert_eq!(
            body.snippet.as_deref(),
            Some("We asked the TIME SERVER twice.")
        );
        assert_eq!(hits[0].title.as_deref(), Some("GPS time server"));
        assert_eq!(hits[0].description.as_deref(), Some("Stratum 1 NTP."));
        // No body line holds the phrase, so the first line with a term wins.
        let hits = search(&snapshot(), &SearchQuery::new("lan gps"));
        assert_eq!(hits[0].snippet.as_deref(), Some("Serves time to the LAN."));
        // An empty query has no snippet.
        assert!(search(&snapshot(), &SearchQuery::new(""))
            .iter()
            .all(|h| h.snippet.is_none()));
    }

    #[test]
    fn snippets_are_stripped_and_cut_by_characters() {
        let line = "\u{e9}".repeat(200);
        let text = format!("---\ntitle: Long\n---\n  {line}  \n");
        let snapshot =
            Snapshot::build(&MemWorkspace::from_files([("a.md", text.as_str())])).unwrap();
        let hits = search(&snapshot, &SearchQuery::new("\u{c9}"));
        let snippet = hits[0].snippet.as_deref().unwrap();
        assert_eq!(snippet, "\u{e9}".repeat(SNIPPET_LEN));
    }

    #[test]
    fn filters_and_limit() {
        let mut query = SearchQuery::new("");
        query.tags = vec!["TIME".to_string()];
        assert_eq!(
            paths(&search(&snapshot(), &query)),
            ["/infra/clock.md", "/infra/time-server.md"]
        );
        let mut query = SearchQuery::new("server");
        query.concept_type = Some("service".to_string());
        query.status = Some("stable".to_string());
        assert_eq!(
            paths(&search(&snapshot(), &query)),
            ["/infra/time-server.md"]
        );
        let mut query = SearchQuery::new("time");
        query.limit = 1;
        assert_eq!(
            paths(&search(&snapshot(), &query)),
            ["/infra/time-server.md"]
        );
        query.limit = 0;
        assert!(search(&snapshot(), &query).is_empty());
    }

    #[test]
    fn only_concepts_carry_search_fields() {
        let snapshot = snapshot();
        assert!(snapshot.get("index.md").unwrap().search_fields().is_none());
        assert!(snapshot
            .get("notes/body.md")
            .unwrap()
            .search_fields()
            .is_some());
    }

    #[test]
    fn hits_serialize_without_the_rank() {
        let hits = search(&snapshot(), &SearchQuery::new("retired"));
        assert_eq!(
            serde_json::to_string(&hits[0]).unwrap(),
            r#"{"path":"/infra/old-ntp.md","match":"1/1","title":"Old NTP server","description":null,"snippet":"Retired.","lines":6,"chars":72}"#
        );
    }

    #[test]
    fn hits_measure_the_whole_file_with_or_without_frontmatter() {
        let with_frontmatter = "---\ntitle: \u{c9}t\u{e9}\n---\nBody \u{e9}t\u{e9}.\nMore.";
        let without = "# \u{c9}t\u{e9}\n\nBody \u{e9}t\u{e9}.\n";
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            ("a.md", with_frontmatter),
            ("b.md", without),
        ]))
        .unwrap();

        let hits = search(&snapshot, &SearchQuery::new("body"));

        let sizes: Vec<(&str, usize, usize)> = hits
            .iter()
            .map(|h| (h.path.as_str(), h.lines, h.chars))
            .collect();
        // a.md: 5 lines, the last unterminated; b.md: 3 lines. Characters
        // are code points, so each accented letter counts once.
        assert_eq!(
            sizes,
            [
                ("/a.md", 5, with_frontmatter.chars().count()),
                ("/b.md", 3, without.chars().count()),
            ]
        );
        assert_eq!(with_frontmatter.chars().count(), 34);
        assert_eq!(without.chars().count(), 17);
    }

    #[test]
    fn an_empty_concept_has_no_lines_or_characters() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([("empty.md", "")])).unwrap();

        let hits = search(&snapshot, &SearchQuery::new(""));

        assert_eq!(paths(&hits), ["/empty.md"]);
        assert_eq!((hits[0].lines, hits[0].chars), (0, 0));
    }

    #[test]
    fn crlf_line_endings_count_as_one_character() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([(
            "a.md",
            "---\r\ntitle: A\r\n---\r\nBody.\r\n",
        )]))
        .unwrap();

        let hits = search(&snapshot, &SearchQuery::new("body"));

        // As the LF file "---\ntitle: A\n---\nBody.\n": 4 lines, 23 characters.
        assert_eq!((hits[0].lines, hits[0].chars), (4, 23));
    }

    #[test]
    fn search_catalogs_merges_by_rank_then_catalog_order_then_path() {
        // "time" is in work's z.md title (tier 0) but only in the bodies of
        // pg's a.md and b.md and of work's a.md (tier 3). Among those, pg
        // comes first (catalog order), even though work's a.md sorts before
        // pg's b.md by path.
        let pg = Snapshot::build(&MemWorkspace::from_files([
            ("b.md", "---\ntype: Note\ntitle: Beta\n---\nAbout time.\n"),
            ("a.md", "---\ntype: Note\ntitle: Alpha\n---\nAbout time.\n"),
        ]))
        .unwrap();
        let work = Snapshot::build(&MemWorkspace::from_files([
            ("z.md", "---\ntype: Note\ntitle: Time\n---\nText.\n"),
            ("a.md", "---\ntype: Note\ntitle: Gamma\n---\nAbout time.\n"),
        ]))
        .unwrap();
        let mut query = SearchQuery::new("time");

        let all = search_catalogs(&[("pg", &pg), ("work", &work)], &query).hits;
        query.limit = 2;
        let two = search_catalogs(&[("pg", &pg), ("work", &work)], &query).hits;

        let order = |hits: &[CatalogHit]| -> Vec<(String, String)> {
            hits.iter()
                .map(|hit| (hit.catalog.clone(), hit.hit.path.clone()))
                .collect()
        };
        assert_eq!(
            order(&all),
            [
                ("work".to_string(), "/z.md".to_string()),
                ("pg".to_string(), "/a.md".to_string()),
                ("pg".to_string(), "/b.md".to_string()),
                ("work".to_string(), "/a.md".to_string()),
            ]
        );
        assert_eq!(order(&two), order(&all)[..2]);
        let json = serde_json::to_value(&all[0]).unwrap();
        assert_eq!(json["catalog"], "work");
        assert_eq!(json["path"], "/z.md");
    }

    fn pets() -> Snapshot {
        Snapshot::build(&MemWorkspace::from_files([
            (
                "pets/cats.md",
                "---\ntype: Note\ntitle: Sam's cats\ndescription: The names of Sam's cats.\n---\n\
                 The two cats are called Miso and Pickle.\n",
            ),
            (
                "people/sam.md",
                "---\ntype: Note\ntitle: Sam\n---\nSam lives in the north.\n",
            ),
        ]))
        .unwrap()
    }

    fn one(snapshot: &Snapshot, text: &str) -> SearchOutcome {
        search_catalogs(&[("pg", snapshot)], &SearchQuery::new(text))
    }

    #[test]
    fn a_natural_question_is_a_full_match_with_ignored_stopwords() {
        let outcome = one(&pets(), "what are Sam's cats called");

        assert_eq!(outcome.ignored_terms, ["what", "are"]);
        assert!(!outcome.partial && outcome.miss.is_none() && outcome.total.is_none());
        let hits: Vec<_> = outcome.hits.iter().map(|h| &h.hit).collect();
        assert_eq!(
            paths(&hits.iter().map(|h| (*h).clone()).collect::<Vec<_>>()),
            ["/pets/cats.md"]
        );
        assert_eq!(hits[0].match_summary, "3/3");
    }

    #[test]
    fn stemming_finds_the_same_concept_for_another_phrasing() {
        let outcome = one(&pets(), "names of Sam's cat");

        assert_eq!(outcome.ignored_terms, ["of"]);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].hit.path, "/pets/cats.md");
        assert_eq!(outcome.hits[0].hit.match_summary, "3/3");
    }

    #[test]
    fn punctuation_and_hyphens_split_terms_alike_in_query_and_index() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([(
            "a.md",
            "---\ntitle: Foo-bar\n---\nThe foo-bar tool.\n",
        )]))
        .unwrap();

        for text in ["foo bar", "foo-bar", "bar, foo!"] {
            let outcome = one(&snapshot, text);
            assert_eq!(outcome.hits.len(), 1, "{text}");
            assert_eq!(outcome.hits[0].hit.match_summary, "2/2", "{text}");
        }
    }

    #[test]
    fn a_partial_match_is_labelled() {
        let outcome = one(&pets(), "Sam's cats are called Biscuit");

        // Content terms: sam, cats, called, biscuit; cats.md has 3 of 4,
        // sam.md has 1 of 4 (below the floor).
        assert!(outcome.partial);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].hit.match_summary, "3/4, unmatched: biscuit");
        assert!(outcome.miss.is_none());
    }

    #[test]
    fn a_partial_match_fills_the_slots_after_the_full_one() {
        // cats.md matches "sam" and "cats" (2/2); sam.md matches only "sam"
        // (1/2, exactly at the partial floor), so it fills a slot, labelled.
        let outcome = one(&pets(), "sam cats");

        assert_eq!(outcome.hits.len(), 2);
        assert_eq!(outcome.hits[0].hit.path, "/pets/cats.md");
        assert_eq!(outcome.hits[0].hit.match_summary, "2/2");
        assert_eq!(outcome.hits[1].hit.path, "/people/sam.md");
        assert_eq!(outcome.hits[1].hit.match_summary, "1/2, unmatched: cats");
        assert!(outcome.partial && outcome.total.is_none());
    }

    #[test]
    fn a_full_match_in_one_catalog_leads_a_partial_in_another() {
        let full = Snapshot::build(&MemWorkspace::from_files([(
            "pets/cats.md",
            "---\ntitle: Sam's cats\n---\nCats.\n",
        )]))
        .unwrap();
        let partial = Snapshot::build(&MemWorkspace::from_files([(
            "people/sam.md",
            "---\ntitle: Sam\n---\nSam lives in the north.\n",
        )]))
        .unwrap();

        for catalogs in [
            [("full", &full), ("partial", &partial)],
            [("partial", &partial), ("full", &full)],
        ] {
            let outcome = search_catalogs(&catalogs, &SearchQuery::new("sam cats"));

            assert_eq!(outcome.hits.len(), 2);
            assert_eq!(outcome.hits[0].catalog, "full");
            assert_eq!(outcome.hits[1].catalog, "partial");
            assert!(outcome.partial);
        }
        // Alone, the partial catalog returns its 1/2 match, flagged.
        let alone = search_catalogs(&[("partial", &partial)], &SearchQuery::new("sam cats"));
        assert!(alone.partial);
        assert_eq!(alone.hits[0].hit.match_summary, "1/2, unmatched: cats");
    }

    #[test]
    fn a_question_quoted_in_a_note_does_not_hide_the_answer() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            (
                "notes/search.md",
                "---\ntitle: Search notes\n---\nA test asked what are Sam's cats called.\n",
            ),
            (
                "pets/cats.md",
                "---\ntitle: Pets\n---\nSam has two cats: Biscuit and Mochi.\n",
            ),
        ]))
        .unwrap();

        let outcome = one(&snapshot, "what are Sam's cats called");

        assert_eq!(outcome.hits.len(), 2);
        assert_eq!(outcome.hits[0].hit.path, "/notes/search.md");
        assert_eq!(outcome.hits[0].hit.match_summary, "3/3");
        assert_eq!(outcome.hits[1].hit.path, "/pets/cats.md");
        assert_eq!(outcome.hits[1].hit.match_summary, "2/3, unmatched: called");
        assert!(outcome.partial);
    }

    #[test]
    fn every_full_match_ranks_above_every_partial_one() {
        // The deprecated full match still leads the live partial one.
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            (
                "a.md",
                "---\ntitle: A\nstatus: deprecated\n---\nRiver boat.\n",
            ),
            ("b.md", "---\ntitle: River boat\n---\nBody.\n"),
            ("c.md", "---\ntitle: River\n---\nOnly the river.\n"),
        ]))
        .unwrap();

        let outcome = one(&snapshot, "river boat");

        let summaries: Vec<&str> = outcome
            .hits
            .iter()
            .map(|h| h.hit.match_summary.as_str())
            .collect();
        assert_eq!(summaries, ["2/2", "2/2", "1/2, unmatched: boat"]);
        assert_eq!(outcome.hits[2].hit.path, "/c.md");
    }

    #[test]
    fn a_match_below_the_floor_never_fills_a_slot() {
        // sam.md matches 1 of 3 terms.
        let outcome = one(&pets(), "sam zebras hiding");

        assert!(outcome.hits.is_empty() && !outcome.partial);
        assert!(outcome.miss.is_some());
    }

    #[test]
    fn enough_full_matches_leave_no_room_for_partial_ones() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            ("a.md", "---\ntitle: A\n---\nRiver boat.\n"),
            ("b.md", "---\ntitle: B\n---\nBoat river.\n"),
            ("c.md", "---\ntitle: C\n---\nOnly river.\n"),
        ]))
        .unwrap();
        let mut query = SearchQuery::new("river boat");
        query.limit = 2;

        let outcome = search_catalogs(&[("pg", &snapshot)], &query);

        assert_eq!(outcome.hits.len(), 2);
        assert!(outcome.hits.iter().all(|h| h.hit.match_summary == "2/2"));
        assert!(!outcome.partial);
        assert_eq!(outcome.total, Some(3));
    }

    #[test]
    fn every_word_missing_names_the_words() {
        let outcome = one(&pets(), "where are the zebras hiding");

        assert!(outcome.hits.is_empty() && !outcome.partial);
        assert_eq!(outcome.ignored_terms, ["where", "are", "the"]);
        assert_eq!(
            outcome.miss.as_deref(),
            Some("no concept contains any of: zebras, hiding")
        );
    }

    #[test]
    fn below_the_floor_names_the_closest_concept() {
        let outcome = one(&pets(), "sam zebras hiding");

        assert!(outcome.hits.is_empty());
        assert_eq!(
            outcome.miss.as_deref(),
            Some("nothing reached half coverage; closest: /people/sam.md 1/3 (matched: sam; unmatched: zebras, hiding)")
        );
    }

    #[test]
    fn a_miss_counts_the_concepts_holding_each_term() {
        let outcome = one(&pets(), "sam zebras hiding");

        let counts: Vec<(&str, usize)> = outcome
            .term_hits
            .as_ref()
            .expect("term hits")
            .iter()
            .map(|(term, count)| (term.as_str(), *count))
            .collect();
        // `sam` is in both concepts (title, body, `Sam's cats`).
        assert_eq!(counts, [("hiding", 0), ("sam", 2), ("zebras", 0)]);
    }

    #[test]
    fn a_total_miss_counts_zero_for_every_term() {
        let outcome = one(&pets(), "zebras hiding");

        assert!(outcome.miss.is_some());
        let counts = outcome.term_hits.expect("term hits");
        assert!(counts.len() == 2 && counts.values().all(|count| *count == 0));
    }

    #[test]
    fn term_counts_need_a_catalog_searched() {
        let none = search_catalogs(&[], &SearchQuery::new("zebras hiding"));
        let empty = Snapshot::build(&MemWorkspace::from_files([])).unwrap();

        assert!(none.miss.is_some() && none.term_hits.is_none());
        let counts = one(&empty, "zebras hiding").term_hits.expect("term hits");
        assert!(counts.len() == 2 && counts.values().all(|count| *count == 0));
    }

    #[test]
    fn a_miss_without_content_terms_has_no_counts() {
        let empty = Snapshot::build(&MemWorkspace::from_files([])).unwrap();

        let outcome = one(&empty, "");

        assert_eq!(
            outcome.miss.as_deref(),
            Some("no concept passes the filters")
        );
        assert!(outcome.term_hits.is_none());
    }

    #[test]
    fn hits_carry_no_term_counts() {
        assert!(one(&pets(), "sam").term_hits.is_none());
        assert!(one(&pets(), "sam cats zebras").term_hits.is_none());
    }

    #[test]
    fn the_closest_concept_is_chosen_by_coverage_before_deprecation() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            ("a/stable.md", "---\ntitle: S\n---\nalpha.\n"),
            (
                "b/old.md",
                "---\ntitle: O\nstatus: deprecated\n---\nalpha bravo.\n",
            ),
        ]))
        .unwrap();

        let outcome = one(&snapshot, "alpha bravo charlie delta echo");

        assert!(outcome.hits.is_empty());
        assert_eq!(
            outcome.miss.as_deref(),
            Some("nothing reached half coverage; closest: /b/old.md 2/5 (matched: alpha, bravo; unmatched: charlie, delta, echo)")
        );
    }

    #[test]
    fn a_query_of_only_stopwords_still_searches() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([(
            "a.md",
            "---\ntitle: The Who\n---\nA band.\n",
        )]))
        .unwrap();

        let outcome = one(&snapshot, "the who");

        assert!(outcome.ignored_terms.is_empty());
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].hit.match_summary, "2/2");
    }

    #[test]
    fn two_full_matches_are_both_returned_and_truncation_reports_the_total() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            ("a.md", "---\ntitle: A\n---\nA river boat.\n"),
            ("b.md", "---\ntitle: B\n---\nA boat on the river.\n"),
            ("c.md", "---\ntitle: C\n---\nRiver boats again.\n"),
        ]))
        .unwrap();
        let both = one(&snapshot, "river boat");
        assert_eq!(both.hits.len(), 3);
        assert!(!both.partial && both.total.is_none());

        let mut query = SearchQuery::new("river boat");
        query.limit = 2;
        let cut = search_catalogs(&[("pg", &snapshot)], &query);

        assert_eq!(cut.hits.len(), 2);
        assert_eq!(cut.total, Some(3));
    }

    #[test]
    fn path_words_are_searchable_but_rank_below_content() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            (
                "notes/kitchen/x.md",
                "---\ntitle: X\n---\nA jar of flour.\n",
            ),
            (
                "notes/y.md",
                "---\ntitle: Y\n---\nThe kitchen jar of flour.\n",
            ),
        ]))
        .unwrap();

        let outcome = one(&snapshot, "kitchen jar");

        let found: Vec<&str> = outcome.hits.iter().map(|h| h.hit.path.as_str()).collect();
        assert_eq!(found, ["/notes/y.md", "/notes/kitchen/x.md"]);
        assert!(outcome.hits.iter().all(|h| h.hit.match_summary == "2/2"));
    }

    #[test]
    fn a_path_only_phrase_ranks_below_scattered_content_terms() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            ("notes/kitchen/x.md", "---\ntitle: P\n---\nA jar.\n"),
            (
                "notes/q.md",
                "---\ntitle: Q\n---\nThe kitchen and a jar x.\n",
            ),
            (
                "notes/r.md",
                "---\ntitle: R\n---\nKitchen first; much later, x.\n",
            ),
        ]))
        .unwrap();

        let outcome = one(&snapshot, "kitchen x");

        let found: Vec<&str> = outcome.hits.iter().map(|h| h.hit.path.as_str()).collect();
        assert_eq!(found.last(), Some(&"/notes/kitchen/x.md"));
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn hits_serialize_match_right_after_path() {
        let hits = search(&pets(), &SearchQuery::new("sam's cats"));

        let json = serde_json::to_string(&hits[0]).unwrap();

        assert!(
            json.starts_with(r#"{"path":"/pets/cats.md","match":"2/2","#),
            "{json}"
        );
    }

    #[test]
    fn an_empty_query_matches_every_concept_with_a_match_line() {
        let hits = search(&pets(), &SearchQuery::new(""));

        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.match_summary == "no terms"));
    }

    #[test]
    fn words_drop_possessives_and_contractions_only() {
        assert_eq!(words("Sam's cats\u{2019} don't"), ["sam", "cats", "don"]);
        assert_eq!(
            words("it's a re-test; 's alone"),
            ["it", "a", "re", "test", "s", "alone"]
        );
    }

    #[test]
    fn cites_matches_entries_exactly_and_ignores_odd_sources() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            (
                "a.md",
                "---\ntype: Note\nsources:\n  - id: Diary\n    resource: R1\n  - id: x\n    resource: R2\n---\n",
            ),
            ("b.md", "---\ntype: Note\nsources: Diary\n---\n"),
            ("c.md", "---\ntype: Note\nsources:\n  - Diary\n---\n"),
        ]))
        .unwrap();
        let found = |id, resource| -> Vec<(String, usize)> {
            let wanted = SourceMatch::new(id, resource).unwrap();
            cites(&snapshot, &wanted)
                .map(|(path, entries)| (path.to_string(), entries.len()))
                .collect()
        };

        assert_eq!(found(Some("diary"), None), [("a.md".to_string(), 1)]);
        assert_eq!(found(None, Some("R2")), [("a.md".to_string(), 1)]);
        assert!(found(Some("diary"), Some("R2")).is_empty());
        assert!(found(None, Some("r1")).is_empty());
        assert!(SourceMatch::new(None, None).is_none());
    }

    /// The hit for `body` (the one concept of a catalog) searched for
    /// `query` with plain snippets.
    fn plain_hit(body: &str, query: &str) -> SearchHit {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([(
            "a.md",
            format!("---\ntitle: A\n---\n{body}").as_str(),
        )]))
        .expect("snapshot");
        let mut search_query = SearchQuery::new(query);
        search_query.plain_snippets = true;
        search(&snapshot, &search_query).remove(0)
    }

    #[test]
    fn a_plain_snippet_reads_emphasis_that_crosses_the_cut() {
        let line = format!(
            "{} **bold words that run past the cut** marmalade",
            "x".repeat(150)
        );
        let hit = plain_hit(&format!("{line}\n"), "marmalade");
        // The raw snippet is unchanged: the line cut at 160 characters, mid-span.
        assert_eq!(hit.snippet.as_deref(), Some(&line[..160]));
        let plain = hit.snippet_text.expect("a plain snippet");
        assert!(!plain.contains('*'), "{plain}");
        assert!(plain.starts_with(&"x".repeat(150)), "{plain}");
        assert!(
            plain.ends_with('\u{2026}') && plain.chars().count() <= SNIPPET_LEN,
            "{plain}"
        );
    }

    #[test]
    fn a_plain_snippet_reads_a_link_that_crosses_the_cut() {
        let line = format!(
            "{} [a link whose text runs past the cut](b.md) marmalade",
            "y".repeat(150)
        );
        let plain = plain_hit(&format!("{line}\n"), "marmalade")
            .snippet_text
            .expect("a plain snippet");
        assert!(!plain.contains('[') && !plain.contains("]("), "{plain}");
        assert!(plain.contains("a link"), "{plain}");
    }

    #[test]
    fn a_plain_snippet_resolves_a_reference_link_and_drops_code_fences() {
        let reference = plain_hit(
            "Read [the guide][g] for marmalade.\n\n[g]: guide.md\n",
            "marmalade",
        );
        assert_eq!(
            reference.snippet_text.as_deref(),
            Some("Read the guide for marmalade.")
        );
        let fenced = plain_hit("Intro.\n\n```sh\nmarmalade --serve\n```\n", "marmalade");
        assert_eq!(fenced.snippet.as_deref(), Some("marmalade --serve"));
        assert_eq!(fenced.snippet_text.as_deref(), Some("marmalade --serve"));
        // The match on a later line of the fence starts the plain snippet,
        // even after a line long enough to fill the cut on its own.
        let later = plain_hit(
            &format!(
                "```sh\nunrelated setup {}\nmarmalade --serve\n```\n",
                "z".repeat(200)
            ),
            "marmalade",
        );
        assert_eq!(later.snippet_text.as_deref(), Some("marmalade --serve"));
    }

    #[test]
    fn a_plain_snippet_reads_a_quote_a_list_item_and_a_table_row() {
        for (body, plain) in [
            ("> marmalade on toast\n", "marmalade on toast"),
            ("- parent\n  - **child** marmalade\n", "child marmalade"),
            (
                "| name | note |\n|---|---|\n| jam | marmalade |\n",
                "jam marmalade",
            ),
        ] {
            let hit = plain_hit(body, "marmalade");
            assert_eq!(hit.snippet_text.as_deref(), Some(plain), "{body}");
        }
    }

    #[test]
    fn plain_snippets_are_made_only_when_asked_for() {
        let hits = search(&snapshot(), &SearchQuery::new("time server"));
        assert!(hits.iter().all(|hit| hit.snippet_text.is_none()));
    }
}

/// One source as `cited_by` lists it when given no filter: the grouping key
/// of its entries, how many concepts cite it, and a title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CitedSource {
    /// The entry id (the spelling that sorts first when entries differ only in case).
    pub source_id: Option<String>,
    /// What was consulted: a URI, a path or a description.
    pub resource: Option<String>,
    /// The source's title (the one that sorts first when entries differ).
    pub title: Option<String>,
    /// How many concepts cite it, each counted once.
    pub cited_by: usize,
}

/// The grouping key of a source: `id` lowercased and `resource` as given,
/// the two comparisons [`SourceMatch`] makes.
type SourceKey = (Option<String>, Option<String>);

/// Counts, in one pass over the catalogs, how many concepts cite each source.
#[derive(Debug, Default)]
pub struct SourceTally {
    /// Each key's first-sorting original id, first-sorting title and count.
    groups: HashMap<SourceKey, (Option<String>, Option<String>, usize)>,
}

impl SourceTally {
    /// Adds every concept of `snapshot`; a concept citing one source
    /// several times counts once for it.
    ///
    /// # Arguments
    /// * `snapshot` - the catalog.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn add(&mut self, snapshot: &Snapshot) {
        for doc in snapshot.concepts() {
            let Some(Value::Seq(items)) = doc.frontmatter().data().and_then(|d| d.get("sources"))
            else {
                continue;
            };
            let mut seen: Vec<SourceKey> = Vec::with_capacity(items.len());
            for item in items {
                let Value::Map(map) = item else { continue };
                let text = |key: &str| map.get(key).and_then(Value::as_str);
                let key = (
                    text("id").map(str::to_lowercase),
                    text("resource").map(str::to_string),
                );
                if key == (None, None) {
                    continue;
                }
                let group = self.groups.entry(key.clone()).or_default();
                // Every entry may supply the spelling and title, so the choice does
                // not depend on entry order; only the first one per concept counts.
                keep_smaller(&mut group.0, text("id"));
                keep_smaller(&mut group.1, text("title"));
                if !seen.contains(&key) {
                    group.2 += 1;
                    seen.push(key);
                }
            }
        }
    }

    /// The sources by count descending, then id, then resource, cut to `limit`.
    ///
    /// # Arguments
    /// * `limit` - the most sources to return.
    ///
    /// # Returns
    /// The kept sources, and whether more existed.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn top(self, limit: usize) -> (Vec<CitedSource>, bool) {
        let mut all: Vec<CitedSource> = self
            .groups
            .into_iter()
            .map(
                |((_, resource), (source_id, title, cited_by))| CitedSource {
                    source_id,
                    resource,
                    title,
                    cited_by,
                },
            )
            .collect();
        // The key (lowercased id, resource) is unique, so this order is
        // total apart from ids that differ only in case; the resource breaks that.
        let order = |a: &CitedSource, b: &CitedSource| {
            b.cited_by
                .cmp(&a.cited_by)
                .then_with(|| a.source_id.cmp(&b.source_id))
                .then_with(|| a.resource.cmp(&b.resource))
        };
        let truncated = all.len() > limit;
        if truncated {
            // Partition the kept head in linear time, then sort only it.
            all.select_nth_unstable_by(limit, order);
            all.truncate(limit);
        }
        all.sort_unstable_by(order);
        (all, truncated)
    }
}

/// Keeps the smaller of `slot` and `candidate`, so the choice does not
/// depend on the order concepts were visited in.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element helper called in a hot loop (parser or analysis)"
    )
)]
fn keep_smaller(slot: &mut Option<String>, candidate: Option<&str>) {
    let Some(candidate) = candidate else { return };
    if slot.as_deref().is_none_or(|current| candidate < current) {
        *slot = Some(candidate.to_string());
    }
}
