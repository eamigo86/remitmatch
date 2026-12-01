//! The matching engine: validation, partitioning, the reference passes, the 1:1 candidate
//! pass, group search and greedy assignment.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aho_corasick::{AhoCorasick, MatchKind as AcMatchKind};
use chrono::{Days, NaiveDate};
use rayon::prelude::*;

use crate::fasthash::{FastMap, FastSet};
use crate::normalize::{Reference, normalize_name, normalize_reference};
use crate::score::{
    EPS, LazyCounts, Signals, Weights, amount_signal, breakdown, date_signal, effective_limit,
    fuzzy_reference_signal_with, meets, name_signal, search_bound, weighted_score,
};
use crate::subset::{GROUP_CANDIDATE_LIMIT, GROUP_SUBSET_LIMIT, find_subsets};
use crate::{
    Error, Invoice, Match, MatchConfig, MatchKind, MatchStatus, Payment, ReconciliationResult,
};

/// Signal names accepted as keys of [`MatchConfig::weights`].
const SIGNALS: [&str; 4] = ["reference", "amount", "name", "date"];

/// Input indices of the invoices and payments of one partition.
type PartitionRows = (Vec<usize>, Vec<usize>);

/// Minimum name signal for a row to enter the pool of a counterparty group search.
const GROUP_NAME_THRESHOLD: f64 = 0.85;

/// Fewest characters of a normalized invoice number for it to count as deliberate.
///
/// Runs of 1 to 4 digits are common by chance in bank text (days, months, counts, cents,
/// years, card endings, times), and letters are not a boundary, so a short alphanumeric
/// number is also found inside words. A match that rests on a shorter number is never
/// `auto` unless the counterparty name corroborates it; see [`is_short_number`].
const SHORT_NUMBER_LEN: usize = 5;

/// Returns whether a normalized invoice number is not empty and has fewer than
/// [`SHORT_NUMBER_LEN`] characters (not bytes).
fn is_short_number(number: &str) -> bool {
    !number.is_empty() && number.chars().count() < SHORT_NUMBER_LEN
}

/// Invoices each payment of a partition mentions exactly, by input index.
/// Invoices each payment of a partition mentions exactly, stored flat.
///
/// Payments are added in ascending row order, so a lookup is a binary search, and the
/// invoices of one payment are ascending and without repeats, the order of a sorted set.
#[derive(Default)]
struct Mentions {
    /// Input rows of the payments that mention at least one invoice, ascending.
    payments: Vec<usize>,
    /// For each of those payments, the end of its invoices in `invoices`.
    ends: Vec<usize>,
    /// The invoice rows of every payment, one run after the other.
    invoices: Vec<usize>,
}

impl Mentions {
    /// Adds payment row `payment`, which must be above every row added before, with the
    /// ascending, distinct rows of the invoices it mentions.
    fn push(&mut self, payment: usize, invoices: &[usize]) {
        debug_assert!(self.payments.last().is_none_or(|&last| last < payment));
        self.payments.push(payment);
        self.invoices.extend_from_slice(invoices);
        self.ends.push(self.invoices.len());
    }

    /// Appends the payments of `other`, whose rows must all be above those held here.
    fn append(&mut self, other: Mentions) {
        debug_assert!(
            self.payments
                .last()
                .zip(other.payments.first())
                .is_none_or(|(last, first)| last < first)
        );
        let offset = self.invoices.len();
        self.payments.extend(other.payments);
        self.ends
            .extend(other.ends.into_iter().map(|end| end + offset));
        self.invoices.extend(other.invoices);
    }

    /// Returns the invoices payment row `payment` mentions, or `None` when it mentions none.
    fn get(&self, payment: usize) -> Option<&[usize]> {
        let at = self.payments.binary_search(&payment).ok()?;
        let start = if at == 0 { 0 } else { self.ends[at - 1] };
        Some(&self.invoices[start..self.ends[at]])
    }

    /// Returns whether payment `payment` mentions invoice `invoice`.
    fn names(&self, payment: usize, invoice: usize) -> bool {
        self.get(payment)
            .is_some_and(|rows| rows.binary_search(&invoice).is_ok())
    }

    /// Returns every mention as an (invoice, payment) pair, payments ascending.
    fn pairs(&self) -> Vec<(usize, usize)> {
        let mut start = 0;
        let mut pairs = Vec::with_capacity(self.invoices.len());
        for (&payment, &end) in self.payments.iter().zip(&self.ends) {
            pairs.extend(self.invoices[start..end].iter().map(|&i| (i, payment)));
            start = end;
        }
        pairs
    }

    /// Returns the invoices that some payment mentions, with repeats across payments.
    fn all_invoices(&self) -> &[usize] {
        &self.invoices
    }
}

/// A payment or invoice row; the anchor of a candidate is the row its search starts from.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Anchor {
    /// A payment, the anchor of a 1:1 or 1:N candidate.
    Payment(usize),
    /// An invoice, the anchor of an N:1 candidate.
    Invoice(usize),
}

/// The rows of one side of a candidate; a single row needs no allocation.
enum Members {
    One(usize),
    Many(Vec<usize>),
}

impl Members {
    /// Returns the input indices, ascending.
    fn as_slice(&self) -> &[usize] {
        match self {
            Self::One(row) => std::slice::from_ref(row),
            Self::Many(rows) => rows,
        }
    }
}

/// A scored set of payments and invoices that has not been assigned yet.
///
/// Both sides are non-empty and hold ascending input indices; one of them has one entry.
struct Candidate {
    anchor: Anchor,
    payments: Members,
    invoices: Members,
    score: f64,
    signals: Signals,
    /// The group was searched in a pool cut to [`GROUP_CANDIDATE_LIMIT`] rows.
    truncated: bool,
}

impl Candidate {
    /// Returns whether the candidate links more than one payment or more than one invoice.
    fn is_group(&self) -> bool {
        self.payments.as_slice().len() + self.invoices.as_slice().len() > 2
    }

    /// Returns whether the candidate is 1:1 and its reference signal is above 0 and below 1,
    /// so it must not be `auto`.
    ///
    /// On a 1:1 candidate the reference signal is 1 when the payment names the invoice exactly,
    /// and a value strictly between 0 and 1 can only come from the misspelled (partial)
    /// search. The signal of a group is the share of its pairs named exactly, so a share
    /// below 1 there is not a misspelling and groups are never held back by this rule.
    fn rests_on_misspelled_reference(&self) -> bool {
        !self.is_group() && self.signals.reference > 0.0 && !meets(self.signals.reference, 1.0)
    }
}

/// Returns every payment and invoice row of the candidate.
fn rows_of(c: &Candidate) -> impl Iterator<Item = Anchor> + '_ {
    let payments = c.payments.as_slice().iter().map(|&p| Anchor::Payment(p));
    payments.chain(c.invoices.as_slice().iter().map(|&i| Anchor::Invoice(i)))
}

/// Normalized inputs shared by every partition.
struct Engine<'a> {
    invoices: &'a [Invoice],
    payments: &'a [Payment],
    config: &'a MatchConfig,
    weights: Weights,
    /// Absolute amount tolerance as an unsigned value; validated to be non-negative.
    tolerance: u64,
    /// Percentage amount tolerance in basis points; validated to be below 10,000.
    bps: u64,
    invoice_number: Vec<String>,
    invoice_name: Names,
    payment_reference: Vec<Reference>,
    payment_name: Names,
    /// Character counts of each normalized invoice number, built when the fuzzy reference
    /// prefilter first needs them.
    invoice_number_counts: Vec<LazyCounts>,
    /// Cache of the name similarity of each pair of distinct names.
    name_scores: NameScores,
    /// Whether this process may use the thread pool; a forked child may not.
    parallel: bool,
    /// Whether a candidate with no reference signal can neither be accepted nor make an
    /// accepted match ambiguous; see [`cannot_matter`].
    skip_unnamed: bool,
    /// The smallest score that reaches the suggest threshold; see [`least_accepted`].
    least_accepted: f64,
}

/// Normalized counterparty names of one side, stored once per distinct text.
struct Names {
    /// For each input row, the position of its name in `distinct`.
    ids: Vec<usize>,
    /// The distinct normalized names, in the order of the raw texts they first come from.
    distinct: Vec<String>,
}

impl Names {
    /// Normalizes the distinct texts of `rows`; `text` reads the raw name of a row.
    fn new<T: Sync>(rows: &[T], parallel: bool, text: impl Fn(&T) -> &str + Sync + Send) -> Self {
        let mut raw: Vec<&str> = if parallel {
            // Default hasher, as for `position` below.
            rows.par_iter()
                .fold(HashSet::new, |mut seen, row| {
                    seen.insert(text(row));
                    seen
                })
                .reduce(HashSet::new, |mut all, seen| {
                    all.extend(seen);
                    all
                })
                .into_iter()
                .collect()
        } else {
            rows.iter()
                .map(&text)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        // Sorted, so the layout does not depend on how the threads were scheduled.
        raw.sort_unstable();
        // Default hasher: the texts are counterparty names from the caller or a bank feed, and
        // a fixed-constant hasher would let crafted names collide.
        let position: HashMap<&str, usize> = raw.iter().enumerate().map(|(k, &t)| (t, k)).collect();
        let normalized = map_rows(&raw, parallel, |&t| normalize_name(t));
        // Different raw texts often normalize to the same name ("Acme S.L." and "ACME").
        let mut distinct: Vec<String> = Vec::new();
        // Default hasher: keyed by normalized names derived from caller text.
        let mut known: HashMap<&str, usize> = HashMap::new();
        let name_of_raw: Vec<usize> = normalized
            .iter()
            .map(|name| {
                *known.entry(name.as_str()).or_insert_with(|| {
                    distinct.push(name.clone());
                    distinct.len() - 1
                })
            })
            .collect();
        Self {
            ids: map_rows(rows, parallel, |row| name_of_raw[position[text(row)]]),
            distinct,
        }
    }

    /// Returns the normalized name of the row with input index `row`.
    fn get(&self, row: usize) -> &str {
        &self.distinct[self.ids[row]]
    }
}

/// Largest number of distinct name pairs whose similarity is cached, 32 MB of scores.
// ponytail: above this many distinct pairs the similarity is computed per candidate, as
// before. Upgrade: a bounded cache that evicts, if such data turns up.
const NAME_SCORE_LIMIT: usize = 1 << 22;

/// The bits that mark a cell of [`NameScores`] as not computed yet: a NaN, which no score is.
const UNSET: u64 = u64::MAX;

/// Name similarity of each pair of distinct names, computed on first use.
///
/// The cells are relaxed atomics: two threads may compute the same pair, and both store the
/// same bits, so no lock is needed and the result never depends on the schedule.
struct NameScores {
    /// Number of distinct invoice names, the width of a row of `cells`.
    width: usize,
    /// One cell per pair, or empty when there are too many pairs to cache.
    cells: Vec<AtomicU64>,
}

impl NameScores {
    /// Starts with nothing computed for `payments` times `invoices` distinct names; caches
    /// nothing when that is more than `limit` pairs.
    fn new(payments: usize, invoices: usize, limit: usize) -> Self {
        let pairs = payments.saturating_mul(invoices);
        Self {
            width: invoices,
            cells: if pairs <= limit {
                (0..pairs).map(|_| AtomicU64::new(UNSET)).collect()
            } else {
                Vec::new()
            },
        }
    }

    /// Returns the score of the pair of distinct names `(payment, invoice)`, calling
    /// `compute` only when it is not cached yet.
    fn get(&self, payment: usize, invoice: usize, compute: impl FnOnce() -> f64) -> f64 {
        let Some(cell) = self.cells.get(payment * self.width + invoice) else {
            return compute();
        };
        let bits = cell.load(Ordering::Relaxed);
        if bits != UNSET {
            return f64::from_bits(bits);
        }
        let score = compute();
        cell.store(score.to_bits(), Ordering::Relaxed);
        score
    }
}

/// Most distinct number lengths for which numbers are looked up by hash instead of scanned
/// with an automaton.
// ponytail: building an automaton for tens of thousands of numbers costs about three times
// its scan, while each length adds one hash lookup per byte of the reference. Upgrade: pick
// per partition from measured costs if lengths vary widely.
const HASHED_LENGTHS_MAX: usize = 3;

/// Finds the invoice numbers that occur in a text, with the invoices that carry each number.
enum NumberIndex<'a> {
    /// Looks up every substring of one of the few lengths that numbers have.
    Lengths {
        lengths: Vec<usize>,
        /// Whether some number starts with this byte; other positions are not looked up.
        first_bytes: Box<[bool; 256]>,
        /// Keyed by caller text, so it uses the default hasher.
        groups: HashMap<&'a str, Vec<usize>>,
    },
    /// Scans the text once for all numbers.
    Automaton {
        automaton: AhoCorasick,
        groups: Vec<Vec<usize>>,
    },
}

impl<'a> NumberIndex<'a> {
    /// Indexes the distinct non-empty `numbers`, each with its invoices; at most
    /// `max_lengths` distinct byte lengths are looked up by hash, otherwise an automaton
    /// is built.
    fn new(numbers: HashMap<&'a str, Vec<usize>>, max_lengths: usize) -> Result<Self, Error> {
        let mut lengths: Vec<usize> = numbers.keys().map(|number| number.len()).collect();
        lengths.sort_unstable();
        lengths.dedup();
        if lengths.len() <= max_lengths {
            let mut first_bytes = Box::new([false; 256]);
            for number in numbers.keys() {
                if let Some(&byte) = number.as_bytes().first() {
                    first_bytes[usize::from(byte)] = true;
                }
            }
            return Ok(Self::Lengths {
                lengths,
                first_bytes,
                groups: numbers,
            });
        }
        let (keys, groups): (Vec<&str>, Vec<Vec<usize>>) = numbers.into_iter().unzip();
        let automaton = AhoCorasick::builder()
            .match_kind(AcMatchKind::Standard)
            .build(&keys)
            .map_err(|e| Error::ReferenceIndex(e.to_string()))?;
        Ok(Self::Automaton { automaton, groups })
    }

    /// Calls `visit` with the byte range and the invoices of every occurrence of a number in
    /// `text`, overlapping ones included.
    fn find(&self, text: &str, mut visit: impl FnMut(usize, usize, &[usize])) {
        match self {
            Self::Lengths {
                lengths,
                first_bytes,
                groups,
            } => {
                for (start, &byte) in text.as_bytes().iter().enumerate() {
                    if !first_bytes[usize::from(byte)] {
                        continue;
                    }
                    for &length in lengths {
                        // `get` is `None` past the end and off a character boundary.
                        let rows = text
                            .get(start..start + length)
                            .and_then(|piece| groups.get(piece));
                        if let Some(rows) = rows {
                            visit(start, start + length, rows);
                        }
                    }
                }
            }
            Self::Automaton { automaton, groups } => {
                for hit in automaton.find_overlapping_iter(text) {
                    visit(hit.start(), hit.end(), &groups[hit.pattern().as_usize()]);
                }
            }
        }
    }
}

/// Which rows are already matched in one partition, plus the matches found so far.
///
/// The flags are shared by all partitions and indexed by input row. A partition only reads
/// and writes the flags of its own rows and partitions share no row, so relaxed atomics are
/// enough and a check is a single load.
struct Assigned<'a> {
    invoice_flags: &'a [AtomicBool],
    payment_flags: &'a [AtomicBool],
    /// Each match with the smallest input index of its payments, used for ordering.
    found: Vec<(usize, Match)>,
}

impl<'a> Assigned<'a> {
    /// Starts a partition with the shared flags of every row.
    fn new(invoice_flags: &'a [AtomicBool], payment_flags: &'a [AtomicBool]) -> Self {
        Self {
            invoice_flags,
            payment_flags,
            found: Vec::new(),
        }
    }

    /// Returns whether the invoice with input index `row` is already matched.
    fn invoice_taken(&self, row: usize) -> bool {
        self.invoice_flags[row].load(Ordering::Relaxed)
    }

    /// Returns whether the payment with input index `row` is already matched.
    fn payment_taken(&self, row: usize) -> bool {
        self.payment_flags[row].load(Ordering::Relaxed)
    }

    /// Marks the invoice with input index `row` as matched.
    fn take_invoice(&mut self, row: usize) {
        self.invoice_flags[row].store(true, Ordering::Relaxed);
    }

    /// Marks the payment with input index `row` as matched.
    fn take_payment(&mut self, row: usize) {
        self.payment_flags[row].store(true, Ordering::Relaxed);
    }
}

/// Runs the 1:1 engine; see [`crate::reconcile`] for the contract.
pub(crate) fn reconcile(
    invoices: &[Invoice],
    payments: &[Payment],
    config: &MatchConfig,
) -> Result<ReconciliationResult, Error> {
    // The owner is taken first: the id checks may already use the thread pool.
    let owner = *POOL_OWNER.get_or_init(std::process::id);
    let parallel = runs_in_parallel(owner, std::process::id());
    validate(invoices, payments, config, parallel)?;
    reconcile_validated(invoices, payments, config, parallel)
}

/// Maps every row with `f`, keeping the input order; the rows run on the thread pool only
/// when `parallel` is set.
fn map_rows<T: Sync, U: Send>(
    rows: &[T],
    parallel: bool,
    f: impl Fn(&T) -> U + Sync + Send,
) -> Vec<U> {
    if parallel {
        rows.par_iter()
            .with_min_len(PARALLEL_GRAIN)
            .map(f)
            .collect()
    } else {
        rows.iter().map(f).collect()
    }
}

/// Rows per task below which a parallel section is not split further.
// ponytail: a fixed grain; small partitions run as one task. Upgrade: tune it from the cost
// of a row if some pass has rows that are far heavier than a candidate scan.
const PARALLEL_GRAIN: usize = 256;

/// Applies `f` to consecutive chunks of `rows` and returns the results in row order; the
/// chunks run on the thread pool only when `parallel` is set.
///
/// One result per chunk, not per row, keeps the number of small allocations down.
fn map_chunks<T: Sync, U: Send>(
    rows: &[T],
    parallel: bool,
    f: impl Fn(&[T]) -> U + Sync + Send,
) -> Vec<U> {
    if parallel {
        rows.par_chunks(PARALLEL_GRAIN).map(f).collect()
    } else {
        rows.chunks(PARALLEL_GRAIN).map(f).collect()
    }
}

/// Maps every row to a list and joins the lists in row order; the rows run on the thread
/// pool only when `parallel` is set.
fn flat_map_rows<T: Sync, U: Send>(
    rows: &[T],
    parallel: bool,
    f: impl Fn(&T) -> Vec<U> + Sync + Send,
) -> Vec<U> {
    let parts = map_chunks(rows, parallel, |chunk| {
        chunk.iter().flat_map(&f).collect::<Vec<U>>()
    });
    let mut joined = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for part in parts {
        joined.extend(part);
    }
    joined
}

/// Runs the engine on validated input, with the per-row setup and the partitions on the
/// thread pool when `parallel` is set.
fn reconcile_validated(
    invoices: &[Invoice],
    payments: &[Payment],
    config: &MatchConfig,
    parallel: bool,
) -> Result<ReconciliationResult, Error> {
    let invoice_number = map_rows(invoices, parallel, |i| normalize_reference(&i.number).text);
    let payment_reference = map_rows(payments, parallel, |p| normalize_reference(&p.reference));
    let invoice_name = Names::new(invoices, parallel, |i| i.counterparty.as_str());
    let payment_name = Names::new(payments, parallel, |p| p.counterparty.as_str());
    let engine = Engine {
        parallel,
        name_scores: NameScores::new(
            payment_name.distinct.len(),
            invoice_name.distinct.len(),
            NAME_SCORE_LIMIT,
        ),
        invoices,
        payments,
        config,
        weights: Weights::from_map(&config.weights),
        tolerance: u64::try_from(config.amount_tolerance_minor).unwrap_or(0),
        bps: u64::try_from(config.amount_tolerance_bps).unwrap_or(0),
        invoice_number_counts: (0..invoices.len()).map(|_| LazyCounts::default()).collect(),
        invoice_number,
        invoice_name,
        payment_reference,
        payment_name,
        skip_unnamed: pruning() && cannot_matter(&Weights::from_map(&config.weights), config, 0.0),
        // Without pruning no score is ignorable: the smallest accepted score is below any.
        least_accepted: if pruning() {
            least_accepted(config.suggest_threshold)
        } else {
            f64::NEG_INFINITY
        },
    };
    let partitions = partitions(invoices, payments);
    let partitions: Vec<&PartitionRows> = partitions.values().collect();
    // Partitions share no rows. Each touches only the flags of its own rows and
    // keeps its own matches; the outcomes are collected in partition order, so the result
    // does not depend on how the threads are scheduled.
    let invoice_taken: Vec<AtomicBool> = (0..invoices.len())
        .map(|_| AtomicBool::new(false))
        .collect();
    let payment_taken: Vec<AtomicBool> = (0..payments.len())
        .map(|_| AtomicBool::new(false))
        .collect();
    let outcomes: Vec<Result<Vec<(usize, Match)>, Error>> = if parallel {
        partitions
            .par_iter()
            .map(|(invoice_rows, payment_rows)| {
                engine.run_partition(&invoice_taken, &payment_taken, invoice_rows, payment_rows)
            })
            .collect()
    } else {
        partitions
            .iter()
            .map(|(invoice_rows, payment_rows)| {
                engine.run_partition(&invoice_taken, &payment_taken, invoice_rows, payment_rows)
            })
            .collect()
    };
    let mut found = Vec::new();
    for outcome in outcomes {
        found.extend(outcome?);
    }
    found.sort_by(|a, b| b.1.score.total_cmp(&a.1.score).then_with(|| a.0.cmp(&b.0)));
    Ok(ReconciliationResult {
        matches: found.into_iter().map(|(_, m)| m).collect(),
        unmatched_payments: unmatched(payments.iter().map(|p| &p.id), &payment_taken),
        unmatched_invoices: unmatched(invoices.iter().map(|i| &i.id), &invoice_taken),
    })
}

/// Returns whether the engine may drop the candidates and searches that cannot matter.
#[cfg(not(test))]
const fn pruning() -> bool {
    true
}

/// Returns whether the engine may drop the candidates and searches that cannot matter; the
/// tests switch it off per thread to compare against the unpruned engine.
#[cfg(test)]
fn pruning() -> bool {
    !tests::NO_PRUNING.with(std::cell::Cell::get)
}

/// Returns whether a candidate whose reference signal is at most `reference` can be ignored.
///
/// Its score is at most the one with the other three signals at 1. When that bound is
/// [`ignorable`], the candidate cannot be accepted, and it cannot make an accepted match
/// ambiguous either: that needs a score within the margin of the accepted match, which scores
/// at least the smallest accepted score, and this candidate is further below it than the
/// margin. It is never above an accepted match.
fn cannot_matter(weights: &Weights, config: &MatchConfig, reference: f64) -> bool {
    let best = Signals {
        reference,
        amount: 1.0,
        name: 1.0,
        date: 1.0,
    };
    let bound = weighted_score(&best, weights);
    ignorable(bound, config, least_accepted(config.suggest_threshold))
}

/// Returns the smallest score that reaches `threshold` under [`meets`].
///
/// Scores are never negative, so the answer is 0 when a score of 0 already reaches the
/// threshold. `threshold` must be between 0 and 1, which validation guarantees.
fn least_accepted(threshold: f64) -> f64 {
    // Non-negative floats order like their bit patterns, and `meets` never turns false as
    // the score grows, so a binary search over the bits finds the first score that passes.
    let (mut low, mut high) = (0.0_f64.to_bits(), threshold.to_bits());
    while low < high {
        let middle = low + (high - low) / 2;
        if meets(f64::from_bits(middle), threshold) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    f64::from_bits(high)
}

/// Returns whether a 1:1 candidate that scores at most `score` can be ignored.
///
/// `least` is the smallest accepted score, from [`least_accepted`]. The candidate is ignored
/// when it fails the acceptance test and also the ambiguity test against `least`, written
/// here exactly as the assignment evaluates it. Both tests only get harder to pass as the
/// accepted score rises or this one falls, so the answer holds for every accepted candidate
/// and for every score below `score`, with no rounding case left over.
fn ignorable(score: f64, config: &MatchConfig, least: f64) -> bool {
    !meets(score, config.suggest_threshold) && least - score + EPS >= config.ambiguity_margin
}

/// The process that first ran `reconcile`, which is the one that owns the thread pool.
static POOL_OWNER: OnceLock<u32> = OnceLock::new();

/// Returns whether the process `current` may use the thread pool that `owner` started.
///
/// A process forked after its parent used rayon inherits the pool's bookkeeping but none of
/// its worker threads, so waiting for them would never return.
// ponytail: a child forked after the parent's first call runs sequentially, setup included.
// Upgrade: a per-process pool rebuilt after the fork (for example with a pthread_atfork hook).
fn runs_in_parallel(owner: u32, current: u32) -> bool {
    owner == current
}

/// Returns the ids whose rows were not taken, in input order.
fn unmatched<'a>(ids: impl Iterator<Item = &'a String>, taken: &[AtomicBool]) -> Vec<String> {
    ids.zip(taken)
        .filter(|&(_, t)| !t.load(Ordering::Relaxed))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Rejects duplicate ids and out-of-range configuration.
///
/// The two id checks are independent and run side by side on the thread pool when `parallel`
/// is set; the error of the invoices still comes before the one of the payments.
fn validate(
    invoices: &[Invoice],
    payments: &[Payment],
    config: &MatchConfig,
    parallel: bool,
) -> Result<(), Error> {
    validate_config(config)?;
    let first_invoice = || first_repeat(invoices.iter().map(|i| i.id.as_str()));
    let first_payment = || first_repeat(payments.iter().map(|p| p.id.as_str()));
    let (invoice, payment) = if parallel {
        rayon::join(first_invoice, first_payment)
    } else {
        (first_invoice(), first_payment())
    };
    if let Some(id) = invoice {
        return Err(Error::DuplicateInvoiceId(id.to_owned()));
    }
    if let Some(id) = payment {
        return Err(Error::DuplicatePaymentId(id.to_owned()));
    }
    Ok(())
}

/// Returns the first id that repeats an earlier one, in iteration order.
fn first_repeat<'a>(ids: impl ExactSizeIterator<Item = &'a str>) -> Option<&'a str> {
    // Default hasher: ids are caller text, and crafted ids must not make the check quadratic.
    let mut seen = HashSet::with_capacity(ids.len());
    ids.into_iter().find(|&id| !seen.insert(id))
}

/// Checks every configuration field the 1:1 engine uses.
fn validate_config(config: &MatchConfig) -> Result<(), Error> {
    let invalid = |message: String| Err(Error::InvalidConfig(message));
    for (field, value) in [
        ("auto_threshold", config.auto_threshold),
        ("suggest_threshold", config.suggest_threshold),
    ] {
        if !(value.is_finite() && (0.0..=1.0).contains(&value)) {
            return invalid(format!("{field} must be between 0 and 1, got {value}"));
        }
    }
    if config.suggest_threshold > config.auto_threshold {
        return invalid("suggest_threshold must not exceed auto_threshold".to_owned());
    }
    if !(config.ambiguity_margin.is_finite() && config.ambiguity_margin >= 0.0) {
        return invalid(format!(
            "ambiguity_margin must be finite and not negative, got {}",
            config.ambiguity_margin
        ));
    }
    if config.amount_tolerance_minor < 0 {
        return invalid(format!(
            "amount_tolerance_minor must not be negative, got {}",
            config.amount_tolerance_minor
        ));
    }
    if !(0..10_000).contains(&config.amount_tolerance_bps) {
        return invalid(format!(
            "amount_tolerance_bps must be between 0 and 9999, got {}",
            config.amount_tolerance_bps
        ));
    }
    for (key, weight) in &config.weights {
        if !SIGNALS.contains(&key.as_str()) {
            return invalid(format!("weights has unknown signal {key:?}"));
        }
        if !(weight.is_finite() && *weight >= 0.0) {
            return invalid(format!(
                "weights[{key}] must be finite and not negative, got {weight}"
            ));
        }
    }
    let sum: f64 = config.weights.values().sum();
    if !(sum.is_finite() && sum > 0.0) {
        return invalid("weights must sum to a positive number".to_owned());
    }
    Ok(())
}

/// Returns whether a hit at bytes `[start, end)` of the normalized reference is a whole
/// mention: neither edge may split a digit run unless whitespace was removed there.
fn is_mention(reference: &Reference, start: usize, end: usize) -> bool {
    let bytes = reference.text.as_bytes();
    let splits_digits = |edge: usize| {
        edge > 0
            && edge < bytes.len()
            && !reference.gap_before(edge)
            && bytes[edge - 1].is_ascii_digit()
            && bytes[edge].is_ascii_digit()
    };
    !splits_digits(start) && !splits_digits(end)
}

/// Groups the rows with a positive amount by scope and upper-cased currency.
fn partitions<'a>(
    invoices: &'a [Invoice],
    payments: &'a [Payment],
) -> BTreeMap<(&'a str, String), PartitionRows> {
    // Rows are first grouped by the raw pair, which costs no allocation per row.
    // Default hasher: scope and currency are caller text.
    let mut raw: HashMap<(&'a str, &'a str), PartitionRows> = HashMap::new();
    for (i, invoice) in invoices.iter().enumerate() {
        if invoice.amount_minor > 0 {
            let key = (invoice.scope.as_str(), invoice.currency.as_str());
            raw.entry(key).or_default().0.push(i);
        }
    }
    for (p, payment) in payments.iter().enumerate() {
        if payment.amount_minor > 0 {
            let key = (payment.scope.as_str(), payment.currency.as_str());
            raw.entry(key).or_default().1.push(p);
        }
    }
    let mut partitions: BTreeMap<(&str, String), PartitionRows> = BTreeMap::new();
    for ((scope, currency), (invoice_rows, payment_rows)) in raw {
        let entry = partitions
            .entry((scope, currency.to_ascii_uppercase()))
            .or_default();
        let merged = !entry.0.is_empty() || !entry.1.is_empty();
        entry.0.extend(invoice_rows);
        entry.1.extend(payment_rows);
        if merged {
            // Currencies that differ only in case share a partition; keep input order.
            entry.0.sort_unstable();
            entry.1.sort_unstable();
        }
    }
    partitions
}

impl Engine<'_> {
    /// Runs the reference passes, the 1:1 candidate pass and the counterparty group passes
    /// on one partition.
    fn run_partition(
        &self,
        invoice_taken: &[AtomicBool],
        payment_taken: &[AtomicBool],
        invoice_rows: &[usize],
        payment_rows: &[usize],
    ) -> Result<Vec<(usize, Match)>, Error> {
        let mut state = Assigned::new(invoice_taken, payment_taken);
        if !invoice_rows.is_empty() && !payment_rows.is_empty() {
            self.search_partition(invoice_rows, payment_rows, &mut state)?;
        }
        Ok(state.found)
    }

    /// Runs the passes on a partition that has rows on both sides.
    fn search_partition(
        &self,
        invoice_rows: &[usize],
        payment_rows: &[usize],
        state: &mut Assigned<'_>,
    ) -> Result<(), Error> {
        // The mentioned 1:1 and 1:N candidates and the N:1 groups of payments naming the same
        // invoice are all built before anything is taken, so they compete in one assignment.
        let (mut candidates, mentions) = self.reference_pass(invoice_rows, payment_rows)?;
        candidates.extend(self.named_payment_groups(&mentions));
        self.assign(candidates, state);

        let mut open: Vec<(i64, usize)> = invoice_rows
            .iter()
            .filter(|&&i| !state.invoice_taken(i))
            .map(|&i| (self.invoices[i].amount_minor, i))
            .collect();
        open.sort_unstable();
        let candidates = flat_map_rows(payment_rows, self.parallel, |&p| {
            if state.payment_taken(p) {
                Vec::new()
            } else {
                self.window_candidates(p, &open, mentions.get(p).is_some())
            }
        });
        self.assign(candidates, state);

        self.match_invoice_groups_by_name(invoice_rows, payment_rows, &mentions, state);
        self.match_payment_groups_by_name(invoice_rows, payment_rows, &mentions, state);
        Ok(())
    }

    /// Returns the name signal of payment `p` and invoice `i`, cached per pair of distinct names.
    fn name_score(&self, p: usize, i: usize) -> f64 {
        let (payment, invoice) = (self.payment_name.ids[p], self.invoice_name.ids[i]);
        self.name_scores.get(payment, invoice, || {
            name_signal(
                &self.payment_name.distinct[payment],
                &self.invoice_name.distinct[invoice],
            )
        })
    }

    /// Returns whether two dates are at most `date_window_days` apart.
    fn within_window(&self, a: NaiveDate, b: NaiveDate) -> bool {
        a.signed_duration_since(b).num_days().unsigned_abs()
            <= u64::from(self.config.date_window_days)
    }

    /// Sums the amounts of the given payments.
    fn payment_total(&self, payments: &[usize]) -> i128 {
        payments
            .iter()
            .map(|&p| i128::from(self.payments[p].amount_minor))
            .sum()
    }

    /// Sums the amounts of the given invoices.
    fn invoice_total(&self, invoices: &[usize]) -> i128 {
        invoices
            .iter()
            .map(|&i| i128::from(self.invoices[i].amount_minor))
            .sum()
    }

    /// Returns the exact limit of the amount difference of a match whose invoices add up to
    /// `invoiced`.
    fn limit(&self, invoiced: i128) -> u128 {
        effective_limit(self.tolerance, self.bps, invoiced)
    }

    /// Returns the limit searches use for a payment of `payment` before the invoices are known.
    fn bound(&self, payment: i64) -> u128 {
        search_bound(self.tolerance, self.bps, payment)
    }

    /// Scores a set of payments against a set of invoices with the given reference signal, or
    /// returns `None` when their totals differ by more than the limit of the match.
    ///
    /// The amount signal reads the difference of the two totals against that limit; the name
    /// signal is the minimum and the date signal the mean over every payment-invoice pair.
    /// `truncated` marks a group found in a pool that had to be cut.
    fn candidate(
        &self,
        anchor: Anchor,
        payments: Members,
        invoices: Members,
        reference: f64,
        truncated: bool,
    ) -> Option<Candidate> {
        let (pay_rows, inv_rows) = (payments.as_slice(), invoices.as_slice());
        let invoiced = self.invoice_total(inv_rows);
        let diff = self.payment_total(pay_rows).abs_diff(invoiced);
        let limit = self.limit(invoiced);
        if diff > limit {
            return None;
        }
        let (mut name, mut date) = (1.0_f64, 0.0_f64);
        for &p in pay_rows {
            for &i in inv_rows {
                name = name.min(self.name_score(p, i));
                date += date_signal(
                    self.payments[p].value_date,
                    self.invoices[i].due_date,
                    self.config.date_window_days,
                );
            }
        }
        let signals = Signals {
            reference,
            amount: amount_signal(diff, limit),
            name,
            date: date / (pay_rows.len() * inv_rows.len()) as f64,
        };
        Some(Candidate {
            anchor,
            payments,
            invoices,
            score: weighted_score(&signals, &self.weights),
            signals,
            truncated,
        })
    }

    /// Scores the 1:1 candidate of payment `p` and invoice `i`, or returns `None` when it
    /// cannot matter.
    ///
    /// A candidate whose score is [`ignorable`] can neither be accepted (it is below the
    /// suggest threshold) nor make an accepted match ambiguous (that needs a score within
    /// the margin of the accepted match, which scores at least the smallest accepted score),
    /// so it is not materialized. This holds for single candidates only:
    /// the group rule counts every fitting group of an anchor, whatever its score.
    fn single_candidate(&self, p: usize, i: usize, reference: f64) -> Option<Candidate> {
        let candidate = self.candidate(
            Anchor::Payment(p),
            Members::One(p),
            Members::One(i),
            reference,
            false,
        )?;
        (!ignorable(candidate.score, self.config, self.least_accepted)).then_some(candidate)
    }

    /// Returns the subsets of `rows` whose amounts add up to `target` within `tolerance`.
    ///
    /// `amount` reads a row's amount. Each subset lists ascending input indices; at most
    /// `max_group_size` rows per subset, none when that is below 2. Only the first
    /// [`GROUP_CANDIDATE_LIMIT`] rows are searched, so the caller orders them by priority;
    /// the flag says whether rows were left out, which makes the search incomplete.
    fn fitting_groups(
        &self,
        rows: &[usize],
        amount: impl Fn(usize) -> i64,
        target: i64,
        tolerance: u128,
    ) -> (Vec<Vec<usize>>, bool) {
        let max_size = self.config.max_group_size;
        if max_size < 2 {
            return (Vec::new(), false);
        }
        let truncated = rows.len() > GROUP_CANDIDATE_LIMIT;
        let rows = &rows[..rows.len().min(GROUP_CANDIDATE_LIMIT)];
        let amounts: Vec<i64> = rows.iter().map(|&r| amount(r)).collect();
        let groups = find_subsets(&amounts, target, tolerance, max_size, GROUP_SUBSET_LIMIT)
            .into_iter()
            .map(|subset| {
                let mut group: Vec<usize> = subset.into_iter().map(|k| rows[k]).collect();
                group.sort_unstable();
                group
            })
            .collect();
        (groups, truncated)
    }

    /// Finds the invoices each payment mentions exactly, in one scan per payment.
    ///
    /// Returns the candidates anchored at the payment whose amount fits (the date window is
    /// ignored): each mentioned invoice alone and each subset of mentioned invoices (1:N).
    /// Also returns every mention, including those whose amount does not fit.
    fn reference_pass(
        &self,
        invoice_rows: &[usize],
        payment_rows: &[usize],
    ) -> Result<(Vec<Candidate>, Mentions), Error> {
        // Default hasher: invoice numbers are caller text.
        let mut by_number: HashMap<&str, Vec<usize>> = HashMap::new();
        for &i in invoice_rows {
            let number = self.invoice_number[i].as_str();
            if !number.is_empty() {
                by_number.entry(number).or_default().push(i);
            }
        }
        let mut candidates = Vec::new();
        let mut all_mentions = Mentions::default();
        if by_number.is_empty() {
            return Ok((candidates, all_mentions));
        }
        let index = NumberIndex::new(by_number, HASHED_LENGTHS_MAX)?;
        // The scan and the candidates of a payment read nothing that another payment writes, so
        // chunks of payments run side by side and their results are joined in payment order.
        let parts = map_chunks(payment_rows, self.parallel, |chunk| {
            let mut found = Vec::new();
            let mut mentions = Mentions::default();
            for &p in chunk {
                if let Some((mentioned, mut own)) = self.payment_mentions(&index, p) {
                    found.append(&mut own);
                    mentions.push(p, &mentioned);
                }
            }
            (found, mentions)
        });
        for (found, mentions) in parts {
            candidates.extend(found);
            all_mentions.append(mentions);
        }
        Ok((candidates, all_mentions))
    }

    /// Returns the invoices payment `p` mentions exactly and the candidates anchored at it,
    /// or `None` when it mentions no invoice.
    fn payment_mentions(
        &self,
        index: &NumberIndex<'_>,
        p: usize,
    ) -> Option<(Vec<usize>, Vec<Candidate>)> {
        let reference = &self.payment_reference[p];
        let mut mentioned = Vec::new();
        index.find(&reference.text, |start, end, rows| {
            if is_mention(reference, start, end) {
                mentioned.extend(rows.iter().copied());
            }
        });
        if mentioned.is_empty() {
            return None;
        }
        // Ascending and without repeats, as a sorted set would hold them.
        mentioned.sort_unstable();
        mentioned.dedup();
        let mut candidates = Vec::new();
        for &i in &mentioned {
            candidates.extend(self.single_candidate(p, i, 1.0));
        }
        let pool = oldest(mentioned.clone(), |i| self.invoices[i].due_date);
        let amount = self.payments[p].amount_minor;
        let (groups, truncated) = self.fitting_groups(
            &pool,
            |i| self.invoices[i].amount_minor,
            amount,
            self.bound(amount),
        );
        for group in groups {
            candidates.extend(self.candidate(
                Anchor::Payment(p),
                Members::One(p),
                Members::Many(group),
                1.0,
                truncated,
            ));
        }
        Some((mentioned, candidates))
    }

    /// Builds the N:1 candidates anchored at each invoice that several payments name.
    ///
    /// Each candidate is a subset of at least two of those payments whose sum fits the invoice.
    /// The pool of an invoice is every payment of the partition that names it, whether or not
    /// that payment also has a 1:1 candidate.
    fn named_payment_groups(&self, mentions: &Mentions) -> Vec<Candidate> {
        // Sorted by invoice and then payment, so a run of pairs is one invoice's namers.
        let mut named = mentions.pairs();
        named.sort_unstable();
        let mut candidates = Vec::new();
        for run in named
            .chunk_by(|a, b| a.0 == b.0)
            .filter(|run| run.len() > 1)
        {
            let i = run[0].0;
            let pool = oldest(run.iter().map(|&(_, p)| p).collect(), |p| {
                self.payments[p].value_date
            });
            let amount = self.invoices[i].amount_minor;
            let (groups, truncated) = self.fitting_groups(
                &pool,
                |p| self.payments[p].amount_minor,
                amount,
                self.limit(i128::from(amount)),
            );
            for group in groups {
                candidates.extend(self.candidate(
                    Anchor::Invoice(i),
                    Members::Many(group),
                    Members::One(i),
                    1.0,
                    truncated,
                ));
            }
        }
        candidates
    }

    /// Scores the open invoices within the amount limit and the date window.
    ///
    /// `open` is sorted by amount, so a binary search bounds the invoices to look at.
    /// A payment that already mentions an invoice exactly gets no fuzzy reference signal.
    fn window_candidates(
        &self,
        payment: usize,
        open: &[(i64, usize)],
        explained: bool,
    ) -> Vec<Candidate> {
        if explained && self.skip_unnamed {
            // Every candidate of an explained payment has reference 0: none can matter.
            return Vec::new();
        }
        let pay = &self.payments[payment];
        // Shared by the invoices this payment is compared with; counted at most once.
        let reference_counts = LazyCounts::default();
        // An upper bound of the limit of every invoice that can fit; the exact limit is checked
        // when the candidate is scored.
        let bound = i64::try_from(self.bound(pay.amount_minor)).unwrap_or(i64::MAX);
        let low = pay.amount_minor.saturating_sub(bound);
        let high = pay.amount_minor.saturating_add(bound);
        let start = open.partition_point(|&(amount, _)| amount < low);
        let end = open.partition_point(|&(amount, _)| amount <= high);
        open[start..end]
            .iter()
            .filter(|&&(_, i)| self.within_window(pay.value_date, self.invoices[i].due_date))
            .filter_map(|&(_, i)| {
                let reference = if explained {
                    0.0
                } else {
                    fuzzy_reference_signal_with(
                        &self.invoice_number[i],
                        &self.payment_reference[payment].text,
                        Some((&self.invoice_number_counts[i], &reference_counts)),
                    )
                };
                self.single_candidate(payment, i, reference)
            })
            .collect()
    }

    /// Returns the share of payment-invoice pairs where the payment names the invoice exactly.
    fn mention_share(&self, mentions: &Mentions, payments: &[usize], invoices: &[usize]) -> f64 {
        let named = payments
            .iter()
            .flat_map(|&p| invoices.iter().map(move |&i| (p, i)))
            .filter(|&(p, i)| mentions.names(p, i))
            .count();
        named as f64 / (payments.len() * invoices.len()) as f64
    }

    /// Matches each open payment, oldest first, to a group of its counterparty's invoices.
    ///
    /// Anchors are taken one at a time and each assigns before the next builds its pool, so
    /// a pool only holds rows that are still free. The pool holds the open invoices whose
    /// name reaches [`GROUP_NAME_THRESHOLD`], that fall inside the date window and that do
    /// not exceed the payment plus the tolerance. The reference signal is the share of pairs
    /// the payment names exactly.
    fn match_invoice_groups_by_name(
        &self,
        invoice_rows: &[usize],
        payment_rows: &[usize],
        mentions: &Mentions,
        state: &mut Assigned<'_>,
    ) {
        let invoices = by_name(
            invoice_rows,
            |r| state.invoice_taken(r),
            &self.invoice_name,
            |i| self.invoices[i].due_date,
        );
        let payments = oldest(
            payment_rows
                .iter()
                .copied()
                .filter(|&p| !state.payment_taken(p))
                .collect(),
            |p| self.payments[p].value_date,
        );
        let mut similar = SimilarBuckets::new(&invoices);
        for p in payments {
            // Without a free mentioned invoice every group has reference share 0.
            let names_one = mentions
                .get(p)
                .is_some_and(|rows| rows.iter().any(|&i| !state.invoice_taken(i)));
            if self.skip_unnamed && !names_one {
                continue;
            }
            let mut candidates = Vec::new();
            let pay = &self.payments[p];
            let bound = i128::try_from(self.bound(pay.amount_minor)).unwrap_or(i128::MAX / 2);
            let limit = i128::from(pay.amount_minor) + bound;
            let pool = similar
                .get(self.payment_name.get(p))
                .iter()
                .flat_map(|rows| {
                    let near = within_days(
                        rows,
                        |i| self.invoices[i].due_date,
                        pay.value_date,
                        self.config.date_window_days,
                    );
                    near.iter().copied()
                })
                .filter(|&i| {
                    !state.invoice_taken(i) && i128::from(self.invoices[i].amount_minor) <= limit
                })
                .collect();
            let pool = oldest(pool, |i| self.invoices[i].due_date);
            let (groups, truncated) = self.fitting_groups(
                &pool,
                |i| self.invoices[i].amount_minor,
                pay.amount_minor,
                self.bound(pay.amount_minor),
            );
            for group in groups {
                let reference = self.mention_share(mentions, &[p], &group);
                candidates.extend(self.candidate(
                    Anchor::Payment(p),
                    Members::One(p),
                    Members::Many(group),
                    reference,
                    truncated,
                ));
            }
            self.assign(candidates, state);
        }
    }

    /// Matches each open invoice, oldest first, to a group of its counterparty's payments.
    ///
    /// Mirror of [`Self::match_invoice_groups_by_name`]: anchors assign one at a time, and
    /// the pool holds the free payments whose name reaches [`GROUP_NAME_THRESHOLD`], inside
    /// the date window and not above the invoice plus the tolerance.
    fn match_payment_groups_by_name(
        &self,
        invoice_rows: &[usize],
        payment_rows: &[usize],
        mentions: &Mentions,
        state: &mut Assigned<'_>,
    ) {
        let payments = by_name(
            payment_rows,
            |r| state.payment_taken(r),
            &self.payment_name,
            |p| self.payments[p].value_date,
        );
        let invoices = oldest(
            invoice_rows
                .iter()
                .copied()
                .filter(|&i| !state.invoice_taken(i))
                .collect(),
            |i| self.invoices[i].due_date,
        );
        let mut similar = SimilarBuckets::new(&payments);
        // Invoices that some payment of the partition names; any other has share 0.
        let mut named: FastSet<usize> = FastSet::default();
        named.extend(mentions.all_invoices().iter().copied());
        for i in invoices {
            if self.skip_unnamed && !named.contains(&i) {
                continue;
            }
            let mut candidates = Vec::new();
            let inv = &self.invoices[i];
            let exact = self.limit(i128::from(inv.amount_minor));
            let limit = i128::from(inv.amount_minor) + i128::try_from(exact).unwrap_or_default();
            let pool = similar
                .get(self.invoice_name.get(i))
                .iter()
                .flat_map(|rows| {
                    let near = within_days(
                        rows,
                        |p| self.payments[p].value_date,
                        inv.due_date,
                        self.config.date_window_days,
                    );
                    near.iter().copied()
                })
                .filter(|&p| {
                    !state.payment_taken(p) && i128::from(self.payments[p].amount_minor) <= limit
                })
                .collect();
            let pool = oldest(pool, |p| self.payments[p].value_date);
            let (groups, truncated) = self.fitting_groups(
                &pool,
                |p| self.payments[p].amount_minor,
                inv.amount_minor,
                exact,
            );
            for group in groups {
                let reference = self.mention_share(mentions, &group, &[i]);
                candidates.extend(self.candidate(
                    Anchor::Invoice(i),
                    Members::Many(group),
                    Members::One(i),
                    reference,
                    truncated,
                ));
            }
            self.assign(candidates, state);
        }
    }

    /// Returns whether the candidate has a reference signal, includes an invoice with a short
    /// number and has a name signal below [`GROUP_NAME_THRESHOLD`], so it must not be `auto`.
    ///
    /// The name signal of a group is already the minimum over its pairs.
    fn rests_on_short_number(&self, c: &Candidate) -> bool {
        c.signals.reference > 0.0
            && !meets(c.signals.name, GROUP_NAME_THRESHOLD)
            && c.invoices
                .as_slice()
                .iter()
                .any(|&i| is_short_number(&self.invoice_number[i]))
    }

    /// Greedily accepts the best candidates whose payments and invoices are all free.
    ///
    /// A match is ambiguous when another candidate of this pass shares a payment or an
    /// invoice with it and scores within the ambiguity margin of it, above or below (any
    /// score, taken or not), or when it is a group and its anchor had more than one fitting
    /// group in this pass, or when its group came from a pool cut to
    /// [`GROUP_CANDIDATE_LIMIT`] rows (the search was incomplete). A candidate that shares
    /// no row with another is never ambiguous by the margin rule.
    fn assign(&self, mut candidates: Vec<Candidate>, state: &mut Assigned<'_>) {
        let config = self.config;
        let mut groups_per_anchor: FastMap<Anchor, usize> = FastMap::default();
        for c in candidates.iter().filter(|c| c.is_group()) {
            *groups_per_anchor.entry(c.anchor).or_default() += 1;
        }
        candidates.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| {
                    a.payments
                        .as_slice()
                        .first()
                        .cmp(&b.payments.as_slice().first())
                })
                .then_with(|| {
                    a.invoices
                        .as_slice()
                        .first()
                        .cmp(&b.invoices.as_slice().first())
                })
                .then_with(|| a.payments.as_slice().cmp(b.payments.as_slice()))
                .then_with(|| a.invoices.as_slice().cmp(b.invoices.as_slice()))
        });
        // Sorted by score, the previous candidate on a row is its nearest neighbor above, so
        // comparing each candidate with the last one seen on each of its rows finds every
        // pair that shares a row and is within the margin.
        let mut contested = vec![false; candidates.len()];
        let mut last: FastMap<Anchor, (f64, usize)> = FastMap::default();
        for (k, c) in candidates.iter().enumerate() {
            for row in rows_of(c) {
                if let Some((above, j)) = last.insert(row, (c.score, k))
                    && above - c.score + EPS < config.ambiguity_margin
                {
                    contested[j] = true;
                    contested[k] = true;
                }
            }
        }
        for (k, c) in candidates.into_iter().enumerate() {
            if !meets(c.score, config.suggest_threshold) {
                // Sorted by score: nothing below this can be accepted either.
                break;
            }
            let (pay_rows, inv_rows) = (c.payments.as_slice(), c.invoices.as_slice());
            if pay_rows.iter().any(|&p| state.payment_taken(p))
                || inv_rows.iter().any(|&i| state.invoice_taken(i))
            {
                continue;
            }
            for &p in pay_rows {
                state.take_payment(p);
            }
            for &i in inv_rows {
                state.take_invoice(i);
            }
            let several_groups = c.is_group() && groups_per_anchor.get(&c.anchor) > Some(&1);
            let unsure = several_groups || c.truncated;
            let status = if contested[k] || unsure {
                MatchStatus::Ambiguous
            } else if meets(c.score, config.auto_threshold)
                && !self.rests_on_short_number(&c)
                && !c.rests_on_misspelled_reference()
            {
                MatchStatus::Auto
            } else {
                MatchStatus::Suggested
            };
            let kind = match (pay_rows.len(), inv_rows.len()) {
                (1, 1) => MatchKind::OneToOne,
                (1, _) => MatchKind::OneToMany,
                _ => MatchKind::ManyToOne,
            };
            // A percentage limit of a group of huge amounts is not an `i64`: saturate rather
            // than report a residual of 0.
            let residual = self.payment_total(pay_rows) - self.invoice_total(inv_rows);
            let residual =
                i64::try_from(residual.clamp(i64::MIN.into(), i64::MAX.into())).unwrap_or_default();
            state.found.push((
                pay_rows.first().copied().unwrap_or_default(),
                Match {
                    kind,
                    status,
                    payment_ids: pay_rows
                        .iter()
                        .map(|&p| self.payments[p].id.clone())
                        .collect(),
                    invoice_ids: inv_rows
                        .iter()
                        .map(|&i| self.invoices[i].id.clone())
                        .collect(),
                    score: c.score,
                    breakdown: breakdown(&c.signals),
                    residual_minor: residual,
                },
            ));
        }
    }
}

/// Buckets the free rows by normalized name, each bucket sorted by date and then input index,
/// so [`within_days`] can cut the date window out of it.
fn by_name<'a>(
    rows: &[usize],
    taken: impl Fn(usize) -> bool,
    names: &'a Names,
    date: impl Fn(usize) -> NaiveDate,
) -> BTreeMap<&'a str, Vec<usize>> {
    let mut buckets: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for &row in rows.iter().filter(|&&r| !taken(r)) {
        buckets.entry(names.get(row)).or_default().push(row);
    }
    for bucket in buckets.values_mut() {
        bucket.sort_unstable_by_key(|&r| (date(r), r));
    }
    buckets
}

/// Returns the rows whose date is at most `days` days from `center`, as a slice of `rows`,
/// which must be sorted by date.
fn within_days(
    rows: &[usize],
    date: impl Fn(usize) -> NaiveDate,
    center: NaiveDate,
    days: u32,
) -> &[usize] {
    let low = center
        .checked_sub_days(Days::new(days.into()))
        .unwrap_or(NaiveDate::MIN);
    let high = center
        .checked_add_days(Days::new(days.into()))
        .unwrap_or(NaiveDate::MAX);
    let start = rows.partition_point(|&r| date(r) < low);
    let end = rows.partition_point(|&r| date(r) <= high);
    &rows[start..end]
}

/// Finds, for each distinct anchor name, the buckets whose name reaches the threshold.
///
/// Names are compared once per distinct pair, not once per row pair, and only for the anchor
/// names that are asked for: an anchor that is skipped costs nothing.
// ponytail: distinct anchor names x distinct bucket names Jaro-Winkler comparisons per
// partition. Upgrade: block the names (first letters or n-grams) before comparing if a
// partition holds tens of thousands of distinct names.
struct SimilarBuckets<'a, 'b> {
    buckets: &'b BTreeMap<&'a str, Vec<usize>>,
    /// Keyed by names from caller text, so it uses the default hasher.
    cache: HashMap<&'b str, Vec<&'b Vec<usize>>>,
}

impl<'a, 'b> SimilarBuckets<'a, 'b> {
    /// Starts with no name compared.
    fn new(buckets: &'b BTreeMap<&'a str, Vec<usize>>) -> Self {
        Self {
            buckets,
            cache: HashMap::new(),
        }
    }

    /// Returns the buckets similar to `name`, comparing on the first request for that name.
    fn get(&mut self, name: &'b str) -> &[&'b Vec<usize>] {
        let buckets = self.buckets;
        self.cache.entry(name).or_insert_with(|| {
            buckets
                .iter()
                .filter(|&(&other, _)| meets(name_signal(name, other), GROUP_NAME_THRESHOLD))
                .map(|(_, rows)| rows)
                .collect()
        })
    }
}

/// Orders rows by date and then input index, so a truncated pool keeps the oldest rows.
fn oldest(mut rows: Vec<usize>, date: impl Fn(usize) -> NaiveDate) -> Vec<usize> {
    rows.sort_by_key(|&r| (date(r), r));
    rows
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    thread_local! {
        /// Set to run the engine without dropping candidates; see [`pruning`].
        pub(super) static NO_PRUNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Builds `scopes` partitions of a few rows each: named, unnamed and grouped payments.
    fn many_partitions(scopes: usize) -> (Vec<Invoice>, Vec<Payment>) {
        let day = |d: u64| NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + chrono::Days::new(d);
        let (mut invoices, mut payments) = (Vec::new(), Vec::new());
        for s in 0..scopes {
            for k in 0..6_i64 {
                invoices.push(Invoice {
                    id: format!("i{s}-{k}"),
                    number: format!("INV-{s}-{k}"),
                    amount_minor: 1_000 + 100 * (k % 3),
                    currency: "EUR".to_owned(),
                    issue_date: day(0),
                    due_date: day(10 + k as u64),
                    counterparty: "Acme S.L.".to_owned(),
                    scope: format!("scope-{s}"),
                });
            }
            for k in 0..5_i64 {
                payments.push(Payment {
                    id: format!("p{s}-{k}"),
                    amount_minor: 1_000 + 100 * (k % 3) + if k == 4 { 1_000 } else { 0 },
                    currency: "EUR".to_owned(),
                    value_date: day(12),
                    reference: if k % 2 == 0 {
                        format!("pago INV-{s}-{k}")
                    } else {
                        "thanks".to_owned()
                    },
                    counterparty: "ACME".to_owned(),
                    scope: format!("scope-{s}"),
                });
            }
        }
        (invoices, payments)
    }

    #[test]
    fn map_rows_keeps_the_input_order_in_both_modes() {
        let rows: Vec<u32> = (0..1_000).collect();
        let expected: Vec<u32> = rows.iter().map(|n| n * 2).collect();
        assert_eq!(map_rows(&rows, true, |n| n * 2), expected);
        assert_eq!(map_rows(&rows, false, |n| n * 2), expected);
    }

    #[test]
    fn flat_map_rows_joins_the_lists_in_row_order_in_both_modes() {
        let rows: Vec<usize> = (0..3_000).collect();
        // Rows of every length, including none.
        let lists = |n: &usize| (0..n % 4).map(|k| n * 10 + k).collect::<Vec<usize>>();
        let expected: Vec<usize> = rows.iter().flat_map(lists).collect();
        assert!(expected.len() > 4_000);
        assert_eq!(flat_map_rows(&rows, true, lists), expected);
        assert_eq!(flat_map_rows(&rows, false, lists), expected);
        // The pool is used only when asked for.
        let on_worker = |parallel: bool| {
            flat_map_rows(&rows, parallel, |_| vec![rayon::current_thread_index()])
        };
        assert!(on_worker(false).iter().all(Option::is_none));
        assert!(on_worker(true).iter().all(Option::is_some));
    }

    #[test]
    fn map_rows_leaves_the_thread_pool_alone_unless_asked() {
        // The test thread is not a pool worker, so a parallel call hands every row to a
        // worker and a sequential call keeps every row here.
        let rows: Vec<u32> = (0..1_000).collect();
        let on_worker =
            |parallel: bool| map_rows(&rows, parallel, |_| rayon::current_thread_index());
        assert!(on_worker(false).iter().all(Option::is_none));
        assert!(on_worker(true).iter().all(Option::is_some));
    }

    #[test]
    fn a_sequential_run_gives_the_same_result_as_a_parallel_one() {
        let (invoices, payments) = many_partitions(30);
        let config = MatchConfig {
            suggest_threshold: 0.3,
            ..MatchConfig::default()
        };
        let parallel = reconcile_validated(&invoices, &payments, &config, true).unwrap();
        let sequential = reconcile_validated(&invoices, &payments, &config, false).unwrap();
        assert!(parallel.matches.len() > 30, "the data must produce matches");
        assert_eq!(parallel, sequential);
    }

    #[test]
    fn names_are_normalized_once_per_distinct_text_and_stored_once_per_distinct_name() {
        let raw = ["Acme S.L.", "ACME", "Acme S.L.", "Beta Inc.", "ACME", ""];
        let build = |parallel: bool| Names::new(&raw, parallel, |text| text);
        for parallel in [false, true] {
            let names = build(parallel);
            assert_eq!(
                names.distinct.len(),
                3,
                "one entry per distinct normalized name"
            );
            for (row, text) in raw.iter().enumerate() {
                assert_eq!(names.get(row), normalize_name(text), "row {row}");
            }
        }
        let (sequential, parallel) = (build(false), build(true));
        assert_eq!(sequential.ids, parallel.ids);
        assert_eq!(sequential.distinct, parallel.distinct);
    }

    #[test]
    fn currencies_that_differ_only_in_case_share_a_partition_in_input_order() {
        let (invoices, payments) = many_partitions(2);
        let recase =
            |k: usize, currency: &str| k.is_multiple_of(2).then(|| currency.to_ascii_lowercase());
        let invoices: Vec<Invoice> = invoices
            .into_iter()
            .enumerate()
            .map(|(k, i)| Invoice {
                currency: recase(k, &i.currency).unwrap_or(i.currency),
                ..i
            })
            .collect();
        let payments: Vec<Payment> = payments
            .into_iter()
            .enumerate()
            .map(|(k, p)| Payment {
                currency: recase(k + 1, &p.currency).unwrap_or(p.currency),
                ..p
            })
            .collect();
        let groups = partitions(&invoices, &payments);
        assert_eq!(groups.len(), 2, "one partition per scope");
        for (_, (invoice_rows, payment_rows)) in groups {
            assert!(invoice_rows.is_sorted() && payment_rows.is_sorted());
            assert_eq!((invoice_rows.len(), payment_rows.len()), (6, 5));
        }
    }

    #[test]
    fn name_scores_are_computed_once_per_distinct_pair() {
        let scores = NameScores::new(3, 2, 6);
        let calls = std::cell::Cell::new(0);
        let get = |p: usize, i: usize| {
            scores.get(p, i, || {
                calls.set(calls.get() + 1);
                (p * 10 + i) as f64 / 100.0
            })
        };
        for _ in 0..3 {
            for (p, i) in [(0, 0), (2, 1), (1, 0), (2, 1)] {
                assert_eq!(get(p, i), (p * 10 + i) as f64 / 100.0);
            }
        }
        assert_eq!(calls.get(), 3, "three distinct pairs were asked for");
    }

    #[test]
    fn name_scores_keep_a_zero_and_skip_the_cache_over_the_limit() {
        let scores = NameScores::new(2, 2, 3);
        let calls = std::cell::Cell::new(0);
        for _ in 0..2 {
            assert_eq!(
                scores.get(1, 1, || {
                    calls.set(calls.get() + 1);
                    0.0
                }),
                0.0
            );
        }
        assert_eq!(calls.get(), 2, "four pairs exceed the limit of three");
        let cached = NameScores::new(2, 2, 4);
        for _ in 0..2 {
            assert_eq!(cached.get(1, 1, || 0.0), 0.0);
        }
    }

    #[test]
    fn within_days_returns_exactly_the_rows_inside_the_window() {
        let day =
            |d: i64| NaiveDate::from_ymd_opt(2024, 3, 1).unwrap() + chrono::Days::new(d as u64);
        let dates: Vec<NaiveDate> = [0, 1, 1, 5, 9, 10, 10, 11, 30].map(day).to_vec();
        let rows: Vec<usize> = (0..dates.len()).collect();
        for center in [day(0), day(10), day(30), day(100)] {
            for window in [0, 1, 5, 10, 365] {
                let expected: Vec<usize> = rows
                    .iter()
                    .copied()
                    .filter(|&r| {
                        center
                            .signed_duration_since(dates[r])
                            .num_days()
                            .unsigned_abs()
                            <= u64::from(window)
                    })
                    .collect();
                assert_eq!(
                    within_days(&rows, |r| dates[r], center, window),
                    expected,
                    "center {center} window {window}"
                );
            }
        }
        let first = [NaiveDate::MIN];
        assert_eq!(
            within_days(&[0], |r| first[r], NaiveDate::MIN, u32::MAX),
            [0]
        );
        let last = [NaiveDate::MAX];
        assert_eq!(
            within_days(&[0], |r| last[r], NaiveDate::MAX, u32::MAX),
            [0]
        );
    }

    /// Every occurrence the index reports in `text`, sorted.
    fn occurrences(index: &NumberIndex<'_>, text: &str) -> Vec<(usize, usize, Vec<usize>)> {
        let mut found = Vec::new();
        index.find(text, |start, end, rows| {
            found.push((start, end, rows.to_vec()))
        });
        found.sort();
        found
    }

    #[test]
    fn numbers_are_found_by_lookup_and_by_automaton_alike() {
        let numbers = || {
            vec![
                ("INV1", vec![0, 4]),
                ("INV12", vec![1]),
                ("12", vec![2]),
                ("É1", vec![3]),
            ]
        };
        let by_lookup = NumberIndex::new(numbers().into_iter().collect(), 4).unwrap();
        let by_automaton = NumberIndex::new(numbers().into_iter().collect(), 0).unwrap();
        assert!(matches!(by_lookup, NumberIndex::Lengths { .. }));
        assert!(matches!(by_automaton, NumberIndex::Automaton { .. }));
        for text in ["", "INV12", "PAGO INV1 INV12 12INV1", "É1É1 INV121", "INV"] {
            assert_eq!(
                occurrences(&by_lookup, text),
                occurrences(&by_automaton, text),
                "{text}"
            );
        }
        let overlapping = occurrences(&by_lookup, "INV12");
        assert_eq!(
            overlapping,
            vec![(0, 4, vec![0, 4]), (0, 5, vec![1]), (3, 5, vec![2])]
        );
    }

    #[test]
    fn more_lengths_than_the_limit_use_the_automaton() {
        let numbers = vec![("AB", vec![0]), ("ABC", vec![1]), ("ABCD", vec![2])];
        assert!(matches!(
            NumberIndex::new(numbers.iter().cloned().collect(), 3).unwrap(),
            NumberIndex::Lengths { .. }
        ));
        assert!(matches!(
            NumberIndex::new(numbers.into_iter().collect(), 2).unwrap(),
            NumberIndex::Automaton { .. }
        ));
    }

    proptest::proptest! {
        #[test]
        fn lookup_and_automaton_find_the_same_occurrences(
            patterns in proptest::collection::btree_set("[AB1\u{c9}]{1,4}", 1..12),
            text in "[AB1\u{c9} ]{0,30}",
        ) {
            let numbers: Vec<(&str, Vec<usize>)> = patterns
                .iter()
                .enumerate()
                .map(|(k, p)| (p.as_str(), vec![k, k + 100]))
                .collect();
            let by_lookup = NumberIndex::new(numbers.iter().cloned().collect(), usize::MAX).unwrap();
            let by_automaton = NumberIndex::new(numbers.into_iter().collect(), 0).unwrap();
            proptest::prop_assert_eq!(
                occurrences(&by_lookup, &text),
                occurrences(&by_automaton, &text)
            );
        }
    }

    #[test]
    fn duplicate_ids_are_reported_in_the_same_order_in_both_modes() {
        let (mut invoices, mut payments) = many_partitions(2);
        let config = MatchConfig::default();
        for parallel in [false, true] {
            assert!(validate(&invoices, &payments, &config, parallel).is_ok());
        }
        payments[3].id = payments[1].id.clone();
        for parallel in [false, true] {
            let error = validate(&invoices, &payments, &config, parallel).unwrap_err();
            assert!(matches!(error, Error::DuplicatePaymentId(ref id) if *id == payments[1].id));
        }
        invoices[5].id = invoices[2].id.clone();
        for parallel in [false, true] {
            // Both sides repeat an id; the invoice error comes first, as in a sequential check.
            let error = validate(&invoices, &payments, &config, parallel).unwrap_err();
            assert!(matches!(error, Error::DuplicateInvoiceId(ref id) if *id == invoices[2].id));
        }
        let bad = MatchConfig {
            auto_threshold: 2.0,
            ..MatchConfig::default()
        };
        assert!(matches!(
            validate(&invoices, &payments, &bad, true),
            Err(Error::InvalidConfig(_))
        ));
    }

    /// One payment of 1,000 against invoices whose amount signals are the given differences
    /// from it, scored on the amount alone with a tolerance of 100 minor units, so an invoice
    /// that differs by `d` scores `1 - d / 100`. Returns the status of each match by invoice.
    fn statuses_for(differences: &[i64], margin: f64) -> Vec<(String, MatchStatus)> {
        let day = NaiveDate::from_ymd_opt(2024, 1, 10).unwrap();
        let invoices: Vec<Invoice> = differences
            .iter()
            .enumerate()
            .map(|(k, d)| Invoice {
                id: format!("i{k}"),
                number: format!("N{k}"),
                amount_minor: 1_000 + d,
                currency: "EUR".to_owned(),
                issue_date: day,
                due_date: day,
                counterparty: "Acme".to_owned(),
                scope: "s".to_owned(),
            })
            .collect();
        let payments = vec![Payment {
            id: "p".to_owned(),
            amount_minor: 1_000,
            currency: "EUR".to_owned(),
            value_date: day,
            reference: String::new(),
            counterparty: "Acme".to_owned(),
            scope: "s".to_owned(),
        }];
        let config = MatchConfig {
            amount_tolerance_minor: 100,
            ambiguity_margin: margin,
            max_group_size: 1,
            weights: [("amount".to_owned(), 1.0)].into_iter().collect(),
            ..MatchConfig::default()
        };
        reconcile(&invoices, &payments, &config)
            .unwrap()
            .matches
            .into_iter()
            .map(|m| (m.invoice_ids[0].clone(), m.status))
            .collect()
    }

    #[test]
    fn a_second_candidate_at_the_pruning_bound_keeps_its_effect_on_the_status() {
        use MatchStatus::{Ambiguous, Suggested};
        let status = |differences: &[i64], margin| {
            let found = statuses_for(differences, margin);
            assert_eq!(found.len(), 1, "one payment, one match: {found:?}");
            found[0].1
        };
        // Scores 0.60 and then 0.55 (exactly threshold - margin), 0.56 and 0.45 (far below).
        assert_eq!(
            status(&[40, 45], 0.05),
            Suggested,
            "at the bound: not ambiguous"
        );
        assert_eq!(
            status(&[40, 44], 0.05),
            Ambiguous,
            "just above it: ambiguous"
        );
        assert_eq!(status(&[40, 55], 0.05), Suggested);
        // With no margin nothing is ambiguous, however close.
        assert_eq!(status(&[40, 40], 0.0), Suggested);
        assert_eq!(status(&[40, 41], 0.0), Suggested);
        assert_eq!(status(&[40, 45], 0.0), Suggested);
        // A first candidate just under the threshold is still accepted through the tolerance.
        assert_eq!(status(&[40, 39], 0.05), Ambiguous);
        // A lone candidate below the threshold is not accepted at all.
        assert!(statuses_for(&[41], 0.05).is_empty());
        assert!(statuses_for(&[41, 45, 70], 0.05).is_empty());
    }

    #[test]
    fn only_a_one_to_one_candidate_can_rest_on_a_misspelled_reference() {
        let candidate = |payments, invoices, reference| Candidate {
            anchor: Anchor::Payment(0),
            payments,
            invoices,
            score: 1.0,
            signals: Signals {
                reference,
                amount: 1.0,
                name: 1.0,
                date: 1.0,
            },
            truncated: false,
        };
        let one = || Members::One(0);
        let two = || Members::Many(vec![0, 1]);
        assert!(candidate(one(), one(), 0.9).rests_on_misspelled_reference());
        assert!(!candidate(one(), one(), 1.0).rests_on_misspelled_reference());
        assert!(!candidate(one(), one(), 0.0).rests_on_misspelled_reference());
        assert!(!candidate(one(), two(), 0.5).rests_on_misspelled_reference());
        assert!(!candidate(two(), one(), 0.5).rests_on_misspelled_reference());
    }

    #[test]
    fn a_number_is_short_under_five_characters_not_bytes() {
        assert!(!is_short_number(""));
        assert!(is_short_number("7"));
        assert!(is_short_number("ABCD"));
        assert!(!is_short_number("ABCDE"));
        assert!(is_short_number("ÁÉÍÓ"), "4 characters, 8 bytes");
        assert!(!is_short_number("ÁÉÍÓÚ"), "5 characters, 10 bytes");
    }

    #[test]
    fn mentions_answer_like_a_map_of_sorted_sets() {
        use std::collections::{BTreeMap, BTreeSet};
        let reference: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::from([
            (2, BTreeSet::from([4, 9, 11])),
            (5, BTreeSet::from([4])),
            (40, BTreeSet::from([0, 1, 2, 3])),
        ]);
        let mut mentions = Mentions::default();
        let mut tail = Mentions::default();
        for (&payment, invoices) in &reference {
            let rows: Vec<usize> = invoices.iter().copied().collect();
            // The first payment goes to one part and the rest to another, joined afterwards.
            if payment < 3 {
                mentions.push(payment, &rows);
            } else {
                tail.push(payment, &rows);
            }
        }
        mentions.append(tail);
        for payment in 0..45 {
            let expected: Option<Vec<usize>> =
                reference.get(&payment).map(|s| s.iter().copied().collect());
            assert_eq!(
                mentions.get(payment).map(<[usize]>::to_vec),
                expected,
                "payment {payment}"
            );
            for invoice in 0..13 {
                let named = reference
                    .get(&payment)
                    .is_some_and(|s| s.contains(&invoice));
                assert_eq!(
                    mentions.names(payment, invoice),
                    named,
                    "{payment} {invoice}"
                );
            }
        }
        let mut all: Vec<usize> = mentions.all_invoices().to_vec();
        all.sort_unstable();
        assert_eq!(all, [0, 1, 2, 3, 4, 4, 9, 11]);
        assert!(Mentions::default().get(0).is_none());
    }

    #[test]
    fn partitions_run_in_parallel_only_in_the_process_that_started_the_pool() {
        assert!(runs_in_parallel(7, 7));
        assert!(!runs_in_parallel(7, 8), "a forked child has no workers");
    }

    #[test]
    fn the_default_weights_prune_candidates_without_a_reference_signal() {
        let config = MatchConfig::default();
        let weights = Weights::from_map(&config.weights);
        // 0.55 against 0.60 - 0.05: the bound holds, so the skip really applies.
        assert!(cannot_matter(&weights, &config, 0.0));
        // With any reference signal the bound rises above the threshold minus the margin.
        assert!(!cannot_matter(&weights, &config, 0.2));
        assert!(!cannot_matter(&weights, &config, 1.0));
    }

    #[test]
    fn a_zero_margin_never_prunes_a_candidate_that_can_be_accepted() {
        // The bound 0.55 equals the threshold, so a perfect candidate would be accepted.
        let config = MatchConfig {
            suggest_threshold: 0.55,
            ambiguity_margin: 0.0,
            ..MatchConfig::default()
        };
        let weights = Weights::from_map(&config.weights);
        assert!(!cannot_matter(&weights, &config, 0.0));
    }

    /// Thresholds and margins in steps of 0.01, where the pruning boundary is easy to hit.
    fn boundary_configs() -> impl Iterator<Item = MatchConfig> {
        (20..=95_u32).flat_map(|t| {
            (0..=20_u32).map(move |m| MatchConfig {
                suggest_threshold: f64::from(t) / 100.0,
                auto_threshold: 1.0,
                ambiguity_margin: f64::from(m) / 100.0,
                ..MatchConfig::default()
            })
        })
    }

    #[test]
    fn the_least_accepted_score_is_the_first_that_meets_the_threshold() {
        // Thresholds at and around `EPS` are met by a score of 0, the lowest there is.
        let tiny = [0.0, 1e-300, EPS / 2.0, EPS, EPS.next_up(), 2.0 * EPS, 1.0];
        let grid = boundary_configs().map(|config| config.suggest_threshold);
        for threshold in tiny.into_iter().chain(grid) {
            let least = least_accepted(threshold);
            assert!(meets(least, threshold), "threshold {threshold}");
            assert!(
                least == 0.0 || !meets(least.next_down(), threshold),
                "threshold {threshold}"
            );
        }
    }

    #[test]
    fn an_ignored_score_never_passes_the_ambiguity_test_of_an_accepted_one() {
        for config in boundary_configs() {
            let least = least_accepted(config.suggest_threshold);
            let edge = config.suggest_threshold - config.ambiguity_margin;
            let scores = [
                edge.next_down(),
                edge,
                edge.next_up(),
                edge - EPS,
                edge + EPS,
            ];
            for score in scores {
                // The test the assignment applies to the best two scores of an anchor.
                let ambiguous = least - score + EPS < config.ambiguity_margin;
                assert!(
                    !(ignorable(score, &config, least) && ambiguous),
                    "threshold {}, margin {}, score {score}",
                    config.suggest_threshold,
                    config.ambiguity_margin,
                );
                assert!(
                    !(ignorable(score, &config, least) && meets(score, config.suggest_threshold))
                );
            }
        }
    }

    /// Builds one scope and one currency with `n` invoices and about as many payments: named,
    /// misspelled and unnamed references, repeated amounts, groups and partial payments.
    fn one_large_partition(n: usize) -> (Vec<Invoice>, Vec<Payment>) {
        let day = |d: u64| NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + chrono::Days::new(d);
        let names = ["Acme S.L.", "ACME", "Beta Corp", "Gamma GmbH", "Delta Inc."];
        let invoices = (0..n)
            .map(|k| Invoice {
                id: format!("i{k}"),
                number: format!("INV-{:05}", k * 7 % n),
                amount_minor: 1_000 + 37 * (k as i64 % 23),
                currency: "EUR".to_owned(),
                issue_date: day(0),
                due_date: day(10 + (k as u64 % 40)),
                counterparty: names[k % names.len()].to_owned(),
                scope: "one".to_owned(),
            })
            .collect();
        let payments = (0..n)
            .map(|k| Payment {
                id: format!("p{k}"),
                amount_minor: 1_000 + 37 * (k as i64 % 23) + if k % 11 == 0 { 37 } else { 0 },
                currency: "EUR".to_owned(),
                value_date: day(12 + (k as u64 % 35)),
                reference: match k % 4 {
                    0 => format!("pago INV-{:05}", k * 7 % n),
                    1 => format!("pago INV-{:05} y INV-{:05}", k * 7 % n, (k + 1) * 7 % n),
                    2 => format!("pago INV-{:05}", (k * 7 % n + 1) % n),
                    _ => "thanks".to_owned(),
                },
                counterparty: names[(k + 1) % names.len()].to_uppercase(),
                scope: "one".to_owned(),
            })
            .collect();
        (invoices, payments)
    }

    #[test]
    fn one_large_partition_gives_the_same_result_whatever_the_threads() {
        let (invoices, payments) = one_large_partition(3_000);
        let config = MatchConfig {
            amount_tolerance_minor: 40,
            suggest_threshold: 0.3,
            ..MatchConfig::default()
        };
        let sequential = reconcile_validated(&invoices, &payments, &config, false).unwrap();
        assert!(
            sequential.matches.len() > 1_000,
            "the data must produce matches"
        );
        for threads in [1, 8, 32] {
            let run = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| reconcile_validated(&invoices, &payments, &config, true).unwrap());
            assert_eq!(run, sequential, "{threads} threads");
        }
    }

    #[test]
    fn the_result_does_not_depend_on_the_number_of_threads() {
        let (invoices, payments) = many_partitions(60);
        let config = MatchConfig {
            suggest_threshold: 0.3,
            ..MatchConfig::default()
        };
        let run = |threads: usize| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| reconcile(&invoices, &payments, &config).unwrap())
        };
        let single = run(1);
        assert!(single.matches.len() > 60, "the data must produce matches");
        assert_eq!(single, run(8));
        assert_eq!(single, run(32));
    }

    type RawInvoice = (usize, i64, usize, u32, usize);
    type RawPayment = (usize, i64, Vec<usize>, u32, usize);

    /// Builds the invoices and payments of a random input: few scopes, amounts, numbers and
    /// names, so references, ties and groups are common.
    fn rows(invoices: Vec<RawInvoice>, payments: Vec<RawPayment>) -> (Vec<Invoice>, Vec<Payment>) {
        const NAMES: [&str; 3] = ["Acme S.L.", "ACME", "Beta Corp"];
        let day = |d: u32| NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + Days::new(d.into());
        let invoices = invoices
            .into_iter()
            .enumerate()
            .map(|(n, (scope, amount, number, due, name))| Invoice {
                id: format!("i{n}"),
                number: if number > 5 {
                    String::new()
                } else {
                    format!("INV-{number}")
                },
                amount_minor: amount,
                currency: "EUR".to_owned(),
                issue_date: day(due),
                due_date: day(due),
                counterparty: NAMES[name].to_owned(),
                scope: scope.to_string(),
            })
            .collect();
        let payments = payments
            .into_iter()
            .enumerate()
            .map(|(n, (scope, amount, tokens, date, name))| Payment {
                id: format!("p{n}"),
                amount_minor: amount,
                currency: "EUR".to_owned(),
                value_date: day(date),
                reference: tokens
                    .into_iter()
                    .map(|t| {
                        if t <= 5 {
                            format!("INV-{t}")
                        } else {
                            "pago".to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                counterparty: NAMES[name].to_owned(),
                scope: scope.to_string(),
            })
            .collect();
        (invoices, payments)
    }

    /// Random configurations; the weights often leave the reference signal too small to matter.
    fn any_config() -> impl Strategy<Value = MatchConfig> {
        let weights = prop_oneof![
            Just(None),
            (0.0..=1.0f64, 0.0..=1.0f64, 0.0..=1.0f64, 0.0..=1.0f64).prop_map(Some),
        ];
        (
            (0..=3i64, prop_oneof![Just(0i64), 0..=2_000i64]),
            (0..=40u32, 0..=4usize),
            (0.0..=1.0f64, 0.0..=1.0f64, 0.0..0.25f64),
            weights,
        )
            .prop_map(
                |((tolerance, bps), (window, group), (a, b, margin), weights)| {
                    let mut config = MatchConfig {
                        amount_tolerance_minor: tolerance,
                        amount_tolerance_bps: bps,
                        date_window_days: window,
                        max_group_size: group,
                        auto_threshold: a.max(b),
                        suggest_threshold: a.min(b),
                        ambiguity_margin: margin,
                        ..MatchConfig::default()
                    };
                    if let Some((r, am, n, d)) = weights {
                        config.weights = [
                            ("reference", r),
                            ("amount", am + 0.01),
                            ("name", n),
                            ("date", d),
                        ]
                        .into_iter()
                        .map(|(k, v)| (k.to_owned(), v))
                        .collect();
                    }
                    config
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        /// Dropping the candidates that cannot be accepted and cannot make an accepted
        /// match ambiguous changes nothing, for every row of a match.
        #[test]
        fn pruning_does_not_change_the_result(
            invoices in prop::collection::vec((0..2usize, 1..=8i64, 0..=7usize, 0..40u32, 0..3usize), 0..24),
            payments in prop::collection::vec(
                (0..2usize, 1..=10i64, prop::collection::vec(0..=7usize, 0..4), 0..40u32, 0..3usize),
                0..24,
            ),
            config in any_config(),
        ) {
            let (invoices, payments) = rows(invoices, payments);
            validate(&invoices, &payments, &config, false).unwrap();
            let pruned = reconcile_validated(&invoices, &payments, &config, false).unwrap();
            NO_PRUNING.with(|flag| flag.set(true));
            let full = reconcile_validated(&invoices, &payments, &config, false);
            NO_PRUNING.with(|flag| flag.set(false));
            prop_assert_eq!(pruned, full.unwrap());
        }
    }
}
