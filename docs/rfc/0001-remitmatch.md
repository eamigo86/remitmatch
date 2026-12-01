# RFC 0001 — remitmatch: matching payments to invoices (Rust + Python)

**Status:** draft · **Type:** RFC 0001 · **Reviewers:** pending · **Date:** 2026-11-22

## Problem and success metrics

Matching payments to invoices is still manual work for many small businesses and finance teams: someone opens the bank statement and searches by hand for the invoice each movement pays.

It's hard because bank descriptions are noisy free text, payer names don't match the names in the ERP, fees change the amount, and one payment can cover several invoices (or the other way round). Python solutions tend to be scripts that link one payment to one invoice through an exact key and leave the rest to a person; the engines that handle groups have no Python API.

**Users:** developers building invoicing, accounting or treasury software in Python. In InvoiceHub, the end user is whoever reviews the reconciliation inbox.

| Metric | v1 target | How it's measured |
| --- | --- | --- |
| Payments matched as `auto` | ≥ 85 % | Generator data with realistic noise |
| Precision of `auto` matches | ≥ 99 % | Against the generator's known solution |
| Time for 100k payments | < 5 s on an 8-core laptop | Reproducible benchmark in the repo |
| Recall on data with grouped and partial payments | ≥ 90 %, and above a one-to-one script | Generator `mixed` dataset against its known solution |
| Run time vs. pandas + rapidfuzz on one-to-one data | Not slower, using all threads | Same dataset and machine |

These targets were initial estimates and were revisited after the first round of benchmarks (2026-11-28). The original speed target, at least 20× over pandas + rapidfuzz, was dropped: a vectorized script with an exact dictionary lookup is close to the best possible on one-to-one data that carries invoice numbers, and the measured ratio was between 1.0 and 2.4 (between 0.97 and 2.27 in the measurement of the 0.1.0a7 engine, 2026-12-01). Speed is no longer the claim; the two rows that replace it measure what a script does not do (groups) and that the library does not cost time on the easy case. The measured figures and their caveats are in `benchmarks/README.md`.

## Goal and positioning

A Python library with a Rust core (PyO3) that matches payments to invoices, including split and grouped payments, and explains every match with a per-signal score. It's called `remitmatch`: *remittance matching* is the accounts-receivable term for linking an incoming payment to the invoices it settles. The name is free on PyPI and crates.io, no product uses it, and only 3 GitHub repos do.

`ledgermatch` was rejected: it's already used by a commercial Google Sheets add-on with the same features (exact, near-match, split and grouped), an enterprise reconciliation platform, and about 20 GitHub repos.

The gap it fills: nothing today combines a Python API, a Rust core, 1:N and N:1 matching, explainable matches and exact money.

What it offers over a hand-written pandas script, in order of importance:

1. **Groups and partial payments.** One payment for several invoices and several payments for one invoice are matched, not left unmatched. On the benchmark's `mixed` dataset it finds 93.1 to 94.9 % of the true groups against 88.1 to 88.5 % for a one-to-one script.
2. **Ambiguity is a result, not a silent pick.** When two candidates are about as good, or several groups fit, the match comes back as `ambiguous` for a person to decide.
3. **Every match explains itself.** Each one carries the score of its four signals (reference, amount, name, date), so a review inbox can show why it was proposed.
4. **No knowledge of the invoice number format.** Numbers are found inside free text, exactly or with a typo; a script has to hardcode a prefix or a pattern.
5. **Exact money.** Amounts are integer minor units end to end, including the tolerances.
6. **Time is not the price.** On one-to-one data and all threads it runs about as fast as a vectorized script or faster, from 1.04 times slower to 2.27 times faster (on one thread it takes 0.89 to 1.57 times as long), and partitions spread over the available cores with the GIL released.

It is not an order of magnitude faster than a vectorized script, and it does not claim to be. With one large scope and grouped payments it is 2.1 to 3.0 times slower than the one-to-one script, which does less work there.

| Project | Language | What it lacks compared to this library |
| --- | --- | --- |
| [hyperswitch-reconciliation](https://github.com/juspay/hyperswitch-reconciliation) | Rust | Closest in features (1:1, 1:N, N:M), but it's a service with its own API and Postgres that you deploy; you can't call it in-process |
| [recon-kit](https://github.com/WyattAu/recon-kit) | Rust | 1:1 only and no tolerances, by design; no Python |
| [OpenRec](https://github.com/GrandmasterTash/OpenRec) | Rust | A CLI with YAML and Lua rules, not a Python library |
| [reconPy](https://pypi.org/project/reconPy) | Python | Pure Python and one-to-one only |
| [florecon](https://docs.rs/crate/florecon/0.1.2/source/README.md) | Rust + Wasm | Defining a strategy requires writing Rust |
| [Reconify](https://pkg.go.dev/github.com/reconifyhq/reconify) | Go | No Python interface |
| [ReconProof](https://apify.com/zahi90/reconproof.md) | Closed | Commercial; does handle split and grouped payments |

As a portfolio piece it shows three things: Rust used where it matters in production, public API design, and fintech domain knowledge.

## Scope v1

v1 includes split and grouped payments; what's left out is whatever doesn't help the demo or the benchmark.

**In v1**

- 1:1, 1:N (one payment covers several invoices) and N:1 (one invoice paid in several payments) matching
- Configurable tolerances: amount (absolute and %), date window in days
- Reference extraction from the bank description (invoice number inside free text)
- Counterparty name similarity (normalization + Jaro-Winkler / token set)
- Per-signal score breakdown and status: `auto`, `suggested`, `ambiguous`
- Partitioning by scope and currency: different currencies or companies never match
- Exact money as integer minor units (`i64`), no floats
- Input: lists of Python objects or Arrow tables (Polars/pandas via pyarrow); output: objects + `to_arrow()`
- Parallelism with rayon, releasing the GIL

**Deferred to v2**

- N:M matching (several payments against several invoices at once)
- Currency conversion
- Bank statement parsers (CAMT.053, MT940, OFX)
- Learning from user corrections
- CLI and streaming processing

## Data model and Python API

A single entry point, `reconcile()`, with immutable types and a result you can inspect or export to Arrow. Types are defined in Rust (`#[pyclass]`) and shipped with `.pyi` stubs; this is the contract as seen from Python:

```python
from dataclasses import dataclass, field
from datetime import date
from enum import Enum


@dataclass(frozen=True)
class Invoice:
    """An open receivable that payments can settle.

    Attributes:
        id: Unique invoice identifier in the caller's system.
        number: Human-facing invoice number searched for in payment references.
        amount_minor: Outstanding amount in minor units (e.g. cents).
        currency: ISO 4217 code; invoices only match payments in the same currency.
        issue_date: Date the invoice was issued.
        due_date: Date payment is expected.
        counterparty: Customer name as stored in the ledger.
        scope: Partition key (company, account); different scopes never match.
    """

    id: str
    number: str
    amount_minor: int
    currency: str
    issue_date: date
    due_date: date
    counterparty: str
    scope: str = "default"


@dataclass(frozen=True)
class Payment:
    """A bank movement received that may settle one or more invoices.

    Attributes:
        id: Unique movement identifier from the bank feed.
        amount_minor: Received amount in minor units.
        currency: ISO 4217 code.
        value_date: Date the funds were credited.
        reference: Free-text remittance info / description from the bank.
        counterparty: Payer name as reported by the bank.
        scope: Partition key; must equal the invoice scope to match.
    """

    id: str
    amount_minor: int
    currency: str
    value_date: date
    reference: str
    counterparty: str
    scope: str = "default"


@dataclass(frozen=True)
class MatchConfig:
    """Tolerances and thresholds that drive matching.

    Attributes:
        amount_tolerance_minor: Absolute amount difference accepted (e.g. bank fees).
        date_window_days: Max days between due date and value date.
        max_group_size: Max invoices (1:N) or payments (N:1) in one group; below 2 disables group search.
        auto_threshold: Score at or above which a match is accepted automatically.
        suggest_threshold: Score at or above which a match is proposed for review.
        ambiguity_margin: If a candidate sharing a payment or an invoice scores within this, flag ambiguous.
        weights: Relative weight of each signal in the final score.
        amount_tolerance_bps: Percentage amount difference accepted, in basis points of the invoiced amount (100 is 1 %), from 0 to 9999.
            The limit of a match is the larger of this percentage, rounded down, and amount_tolerance_minor.
    """

    amount_tolerance_minor: int = 0
    date_window_days: int = 30
    max_group_size: int = 5
    auto_threshold: float = 0.90
    suggest_threshold: float = 0.60
    ambiguity_margin: float = 0.05
    weights: dict[str, float] = field(
        default_factory=lambda: {"reference": 0.45, "amount": 0.30, "name": 0.15, "date": 0.10}
    )
    amount_tolerance_bps: int = 0


class MatchKind(Enum):
    """Cardinality of a match."""

    ONE_TO_ONE = "1:1"
    ONE_TO_MANY = "1:N"
    MANY_TO_ONE = "N:1"


class MatchStatus(Enum):
    """How confident the engine is in a proposed match."""

    AUTO = "auto"
    SUGGESTED = "suggested"
    AMBIGUOUS = "ambiguous"


@dataclass(frozen=True)
class Match:
    """A proposed link between payments and invoices.

    Attributes:
        kind: 1:1, 1:N or N:1.
        status: auto, suggested or ambiguous.
        payment_ids: Payments in the match.
        invoice_ids: Invoices in the match.
        score: Final weighted score in [0, 1].
        breakdown: Per-signal scores that explain the final score.
        residual_minor: Amount difference left after matching (fees, rounding).
    """

    kind: MatchKind
    status: MatchStatus
    payment_ids: tuple[str, ...]
    invoice_ids: tuple[str, ...]
    score: float
    breakdown: dict[str, float]
    residual_minor: int


@dataclass(frozen=True)
class ReconciliationResult:
    """Output of a reconciliation run.

    Attributes:
        matches: Proposed matches, best score first.
        unmatched_payments: Payment ids with no acceptable candidate.
        unmatched_invoices: Invoice ids with no acceptable candidate.
    """

    matches: list[Match]
    unmatched_payments: list[str]
    unmatched_invoices: list[str]

    def to_arrow(self) -> "pyarrow.Table":
        """Return matches as a flat Arrow table (one row per payment-invoice pair)."""
        ...


def reconcile(
    invoices: "list[Invoice] | pyarrow.Table",
    payments: "list[Payment] | pyarrow.Table",
    config: MatchConfig | None = None,
) -> ReconciliationResult:
    """Match payments against open invoices.

    Runs in Rust and releases the GIL. Each invoice and payment appears in at
    most one match. Inputs may be Python objects or Arrow tables with the same
    column names as the dataclass fields.

    Args:
        invoices: Open invoices to settle.
        payments: Bank movements received.
        config: Tolerances and thresholds; defaults to MatchConfig().

    Returns:
        Matches with per-signal breakdown, plus unmatched ids on each side.

    Raises:
        ValueError: An id repeats on one side, or the config is invalid.
        TypeError: An input is not a sequence of the expected objects.
    """
    ...
```

Implementation notes for the Python API as shipped on the development branch:

- The dataclass notation above documents the fields, their order and their defaults. The runtime types are native classes (`#[pyclass(frozen)]`), not dataclasses: they take positional or keyword arguments, expose read-only attributes, compare field by field, and `Invoice` and `Payment` are hashable. `MatchConfig`, `Match` and `ReconciliationResult` are not hashable, as a frozen dataclass holding a dict or list would not be. The `dataclasses` helpers (`fields`, `replace`, `asdict`) are not supported; `copy.copy`, `copy.deepcopy` and `pickle` are, through `__reduce__`. There is no `__match_args__`, so keyword patterns work in `match` statements and positional ones do not.
- `MatchConfig.weights` and `Match.breakdown` come back with their keys in alphabetical order, not in insertion order.
- The Rust core exposes the breakdown as a fixed struct, `Breakdown { reference, amount, name, date }` (with `Breakdown::NAMES`, `get` and `iter`, in alphabetical order), not as a map; Python keeps the `dict[str, float]` and builds it when `Match.breakdown` is read. A `Match` built by hand in Python keeps the dict it was given, even if it is incomplete.
- `MatchKind` and `MatchStatus` are real `enum.Enum` classes defined in Python; `Match.kind` and `Match.status` return their members. `MatchConfig.weights=None` selects the default weights.
- `MatchConfig.weights` and `Match.breakdown` return a new `dict` on each access, `Match.payment_ids` and `Match.invoice_ids` are tuples, and the lists of a `ReconciliationResult` are new lists on each access.
- `reconcile` accepts sequences (lists or tuples) of `Invoice` and `Payment` objects, copies them into core structs and runs the core with the GIL released. Errors from the core surface as `ValueError` with the core message (repeated ids, invalid configuration, reference index); an input that is not a sequence of the expected objects raises `TypeError`; an integer that does not fit the native type (for example a negative `date_window_days`) raises `OverflowError`. `TypeError` and `OverflowError` for bad argument values are raised when the objects are constructed, not by `reconcile`. A running `reconcile` does not react to Ctrl-C until it returns, because the GIL is released and the core has no cancellation point.
- Parallelism and `fork`: partitions run on rayon's global pool, which starts at the first `reconcile` call. A process forked after that call has none of the pool's threads, so the core remembers the process id that first ran in parallel and runs the partitions sequentially in any other process; the result is identical, only slower. A child forked before the parent's first call starts its own pool. Python may warn about forking a multi-threaded process.
- Arrow input: `invoices` and `payments` each accept a sequence of objects or any object that exports the Arrow C stream (`__arrow_c_stream__`: pyarrow `Table` and `RecordBatchReader`, Polars `DataFrame`). The arguments are independent. Columns are matched by name, extra columns are ignored and order does not matter. Invoices need `id`, `number`, `amount_minor`, `currency`, `issue_date`, `due_date`, `counterparty`; payments need `id`, `amount_minor`, `currency`, `value_date`, `reference`, `counterparty`; both accept an optional `scope` (a missing column means `"default"`). Accepted types: any Arrow string type or a dictionary of strings for text, any integer type that fits `i64` for `amount_minor` (floats and decimals are rejected, money is never a float), `date32` or `date64` (whole days) for dates (timestamps are rejected). A missing required column or a null in a used column raises `ValueError`, an unsupported column type raises `TypeError`, an integer that does not fit raises `OverflowError`, and every message names the column. Values are never rounded or wrapped. A column name the engine uses must appear once in the table (a duplicate raises `ValueError`; unused duplicates are ignored). Dates must lie within Python's `datetime.date` range (years 1 to 9999), so tables and objects accept the same dates. Multi-chunk and empty tables work, and the result equals the result for the same rows passed as objects.
- "Zero-copy" means that no Python object is created per row: the batches are read through the C stream and each value is copied once into the core structs, which are not columnar. A columnar core API is the upgrade path if that copy ever dominates. Batches are pulled with the GIL held, because a producer may call back into Python; the core structs are built and the core runs with the GIL released.
- Arrow output: `ReconciliationResult.to_arrow()` returns a `pyarrow.Table` with one row per payment-invoice pair of every match, in match order (best score first), then payment order, then invoice order. Columns: `match_index` (uint32, position in `matches`), `kind` and `status` (utf8, the enum values), `payment_id` and `invoice_id` (utf8), `score` (float64), `residual_minor` (int64, repeated on each row of the match), `reference_score`, `amount_score`, `name_score`, `date_score` (float64). Unmatched ids are not in the table; an empty result gives an empty table with the same schema. A signal missing from a hand-built `Match.breakdown` is a null in its column.
- Optional dependency: `pyarrow` is the extra `remitmatch[arrow]` (`pyarrow>=14`, the first version with the PyCapsule interface). It is imported only when `to_arrow()` is called, which raises `ImportError` naming the extra if it is missing; input needs no pyarrow.
- Dependency path for Arrow: the bindings use `pyo3-arrow` 0.21 with `default-features = false`, plus `arrow-array`, `arrow-cast` and `arrow-schema` 60. `arrow-pyarrow` was not usable because its release for arrow 60 requires PyO3 0.29, while the bindings use 0.30. The `pyo3-arrow` path was accepted because it builds with `abi3-py310`, the extension imports and the whole suite passes in an environment without numpy (the `numpy` crate it depends on is linked but NumPy is never imported by this crate), and the bindings need no `unsafe`. The fallback, `arrow-array` with the `ffi` feature and `PyCapsule` directly, would need `unsafe` blocks. The cost is a larger extension and many more crates in the lock file.

Usage example: `result = reconcile(invoices, payments, MatchConfig(amount_tolerance_minor=150))`.

The Rust core exposes the same contract as `remitmatch::reconcile(&[Invoice], &[Payment], &MatchConfig) -> Result<ReconciliationResult, Error>`.

## Matching algorithm

The engine works in passes, from safest to most expensive: whatever one pass matches is removed from the next, so the group search only sees what's still unmatched.

1. **Normalize and partition.** References uppercased with spaces and dashes removed; names without accents or company suffixes (S.L., LLC, Inc.). Currency codes are compared case-insensitively. Data is grouped by `(scope, currency)` and the partitions are processed in parallel with rayon (the thread count follows `RAYON_NUM_THREADS`). Candidate generation also runs in parallel inside a partition (the reference scan with its candidates and the 1:1 candidates, in chunks joined in payment order), so one large scope uses every thread; assignment and the counterparty group passes stay sequential, because each anchor depends on the rows taken before it. A partition shares no row with another, so each one keeps its own state; the outcomes are merged in partition order and sorted once, which makes the result independent of thread scheduling.
2. **Reference pass.** An Aho-Corasick automaton built from the open invoice numbers finds, in a single scan, every invoice each description mentions. Each mentioned invoice is tried alone (amount fits → 1:1) and every subset of 2 to `max_group_size` mentioned invoices is tried together (sum fits → 1:N). Payments that cite the same invoice and add up to it form an N:1: the pool of an invoice is every payment of the partition that names it, whether or not that payment also has a 1:1 candidate, cut to the 24 oldest (and flagged as truncated when cut). The limit applies once, to the group total. The 1:1, 1:N and N:1 candidates of this pass are all built before anything is taken and go through one assignment (step 6), so a group and a single payment for the same invoice compete by score. A number glued to another digit is not a mention and gets no partial reference score either, so `INV-1` is not found inside `INV-10`; whitespace counts as a boundary. This pass does not apply the date window.
3. **1:1 candidates.** An index sorted by amount returns only the invoices within the widest limit a payment of that amount allows; each is then checked against its own limit, filtered by date window and scored. This avoids comparing everything against everything. Fuzzy reference similarity is not used for a payment whose reference already names an open invoice exactly.
4. **1:N groups.** For each unmatched payment: open invoices from the same counterparty (name signal of at least 0.85), within the window and not larger than the payment plus the widest limit it allows. The engine looks for a subset whose sum equals the payment amount ± the limit of that subset, with at most `max_group_size` invoices.
   1. It's a *subset-sum* variant: bounded by a maximum number of candidates (24) and solved with *meet-in-the-middle*; if there are more, the 24 oldest eligible invoices are searched, a group lying beyond them is not found, and at most 32 subsets are kept. The same 24-row limit applies to the invoices a reference mentions.
   2. If more than one subset is valid, the match is flagged `ambiguous`. This holds in every group pass, the reference pass included. A group taken from a truncated pool is also `ambiguous`, because the search was incomplete.
   3. Anchors are taken oldest first (payments by value date), and each anchor chooses among the rows still free after the previous anchors were assigned, instead of one global sort across anchors.
5. **N:1 groups.** The same in reverse: unmatched payments from the same counterparty (name, window and amount filters mirrored) whose sum equals one invoice amount ± the limit of that invoice. A group is proposed only when the sum fits, so partial payments that do not yet add up stay unmatched. Invoices are the anchors, taken oldest first by due date, and each chooses among the payments still free; the 24-row limit and the `ambiguous` rule for truncated pools apply as in step 4.
6. **Global assignment.** All candidates are sorted by score and accepted greedily when none of their ids is already taken. A match is `ambiguous`, never `auto`, when another candidate of the same assignment shares a payment or an invoice with it and scores within `ambiguity_margin` of it, above or below, whatever its score and whether or not its rows end up taken. A candidate that shares no row with another is never contested, and a margin of 0 never flags. Only the neighbors of the match count: a fallback match far below a close pair on its row is not flagged, and a close tie below a high candidate that was not accepted is. Two near-equal payments for one invoice are therefore flagged just as two near-equal invoices for one payment are. Ambiguity is evaluated per assignment: the mention-driven candidates of step 2 form one, the 1:1 candidates of step 3 another, and each anchor of the counterparty passes (steps 4 and 5) its own. Rows with a non-positive amount never match.
7. **Final status.** `auto` if the score is at or above `auto_threshold`, the match is not ambiguous, and it does not rest on a short invoice number without a corroborating name; `suggested` if at or above `suggest_threshold`; everything else stays unmatched. A match rests on a short invoice number when its reference signal is above 0, it includes an invoice whose normalized number has fewer than 5 characters (`SHORT_NUMBER_LEN`, counted in characters), and its name signal is below 0.85 (`GROUP_NAME_THRESHOLD`; for a group, the minimum over its pairs). Such a match is `suggested` instead of `auto`; score, breakdown and the other rules are not affected. The check runs only for a match that would otherwise be `auto`, in every pass. A second rule keeps a misspelled reference from making a match `auto`: a 1:1 match whose reference signal is above 0 and below 1 is `suggested` instead. On a 1:1 match such a value can only come from the partial search; groups are not affected, because the reference signal of a group is the share of its pairs named exactly. This rule too leaves score, breakdown and the `ambiguous` rules unchanged, and runs only for a match that would otherwise be `auto`.

**Skipped work.** Work that cannot reach the suggest threshold, or influence the ambiguity of a match that does, is skipped without changing any result. With every signal but the reference at 1, an anchor with no reference signal scores at most the weighted sum of those signals; when that bound is at or below `suggest_threshold - ambiguity_margin` (0.55 against 0.60 - 0.05 under the defaults) such an anchor cannot be accepted and cannot make an accepted match ambiguous: an accepted match scores at least `suggest_threshold` and such a candidate is further than the margin below that, and it is never above an accepted match. A payment that names an open invoice exactly therefore gets no 1:1 candidates, and a payment (or invoice) that no open invoice (or payment) of the partition names is not searched for a counterparty group. Counterparty names are compared lazily, once per distinct name that is searched. The partial reference search first compares character counts: a similarity of at least 0.8 allows at most `floor(0.2 * (L + 1))` edits for a number of `L` characters, and every edit repairs at most one character missing from the reference.

**Amount limit.** The limit of a match is the larger of `amount_tolerance_minor` and `amount_tolerance_bps` basis points of the invoiced amount, rounded down: the one invoice in a 1:1 or N:1 match, the sum of the invoices in a 1:N match. It is computed in 128-bit integers, never in floats. A search that runs before the invoices are known (the amount index of step 3, the subset search of step 4) uses an upper bound of the limit for that payment, `max(amount_tolerance_minor, ceil(p * bps / (10000 - bps)))` for a payment of amount `p`, and every result is then checked against its exact limit. With `amount_tolerance_bps = 0` the limit is `amount_tolerance_minor` and the results are unchanged.

**Scoring.** A weighted sum of four signals in [0, 1], also returned individually in `breakdown`. The weighted sum is divided by the sum of the weights:

| Signal | How it's computed | Default weight |
| --- | --- | --- |
| Reference | 1 if the exact number appears; partial if a sliding window of the reference has a normalized Damerau-Levenshtein similarity of at least 0.8 (numbers shorter than 4 characters get no partial score) | 0.45 |
| Amount | 1 if exact; decreases linearly to 0 at the limit of the match | 0.30 |
| Name | Jaro-Winkler on normalized names | 0.15 |
| Date | 1 within 3 days of the due date; decreases linearly to the end of the window | 0.10 |

The length of the invoice number and a misspelled reference do not change the score, only the status: see step 7 for short numbers and for 1:1 matches with a partial reference.

**Group scoring.** The same four signals, computed over the payment-invoice pairs of the group: reference is the share of pairs where the payment names the invoice exactly (no partial score in groups), amount reads the difference between the two totals, name is the minimum over the pairs, and date is the mean over the pairs.

Greedy assignment is enough for v1; the Hungarian algorithm for optimal 1:1 assignment is a follow-up improvement measured in the benchmarks.

## Rust architecture, packaging and CI

Two crates in one workspace: the core knows nothing about Python, so it's tested and benchmarked with Rust tooling and also published on crates.io.

```text
remitmatch/
├── Cargo.toml              # workspace
├── pyproject.toml          # maturin as build backend
├── crates/
│   ├── remitmatch/         # pure Rust core, published on crates.io as remitmatch
│   │   └── benches/        # criterion
│   └── remitmatch-py/      # PyO3: #[pyclass], Arrow conversion, GIL release; publish = false
├── python/remitmatch/      # __init__.py, .pyi stubs, py.typed
├── tests/                  # pytest + hypothesis
├── benchmarks/             # comparison against pure Python, pandas and reconPy
└── docs/                   # mkdocs-material
```

| Piece | Choice | Reason |
| --- | --- | --- |
| Bindings | PyO3 + maturin | De facto standard; builds wheels for Linux, macOS and Windows |
| ABI | `abi3` (Python ≥ 3.10) | One wheel per platform works for every Python version |
| Parallelism | rayon, one task per partition | Scales with cores; the GIL is released for the whole computation |
| References | `aho-corasick` crate | Searches thousands of invoice numbers in one pass |
| Similarity | `strsim` crate (Jaro-Winkler) | Simple, no heavy dependencies |
| Name normalization | `unicode-normalization` crate | Accent stripping for names |
| Arrow | `arrow-rs` + PyCapsule interface | Zero-copy input and output from Polars or pandas |
| CI | GitHub Actions + `maturin-action` | Rust and Python tests, per-platform wheels |
| Publishing | PyPI Trusted Publishing | No tokens; same flow as my other packages |

Quality: `clippy` and `rustfmt` for Rust, `ruff` and `mypy` for Python, and coverage with Codecov as in django-graphex.

## Tests and benchmarks

A synthetic data generator with a known solution serves both the accuracy tests and the benchmarks.

**Generator.** Creates N invoices and their payments with controlled noise: bank fees, misspelled references, abbreviated names, partial payments and grouped payments. It stores the correct solution so accuracy can be measured.

**Tests**

- Property tests (proptest in Rust, hypothesis in Python): no id appears in two matches; every match respects its limit; currencies and scopes never cross.
- Golden cases: small hand-written files for each match type and each edge case.
- Precision and recall against the generator's solution, per match type.

**Benchmarks**

| Dimension | Values |
| --- | --- |
| Size | 10k, 100k and 1M payments |
| Compared against | Pure Python, pandas + rapidfuzz, reconPy |
| Metrics | Total time, peak memory, precision and recall |
| Tools | criterion (Rust), `benchmarks/run.py` (Python) |

The Python benchmarks use a runner script instead of pytest-benchmark because each run needs its own process to measure peak memory. reconPy turned out not to fit the task (it has no absolute amount tolerance and joins on exact columns), so the measured comparison covers pure Python and pandas + rapidfuzz; see `benchmarks/README.md`.

Results go in the README as a table and a chart, with the script to reproduce them. This is the part most likely to be shared on LinkedIn.

## Integration with InvoiceHub

InvoiceHub is the library's first real user: the user uploads a bank statement and the system marks invoices as paid (see [RFC 0005](0005-reconciliation.md)).

1. The user uploads the statement (CSV in v1) and it's saved to file storage.
2. A Celery task parses it, loads the tenant's open invoices and calls `reconcile()`.
3. `auto` matches are applied directly; `suggested` and `ambiguous` ones go to a review inbox.
4. In the inbox, the UI (HTMX) shows the score breakdown and the user accepts, rejects or reassigns.
5. For `ambiguous` matches, an LLM can explain in plain language why it's unsure and which option it suggests. AI only steps in on the hard cases and never decides on its own.

This way InvoiceHub shows Rust, Celery, multi-tenancy and applied AI together in one flow.

## Milestones and open decisions

The library takes weeks 3 to 6 of the 12-week plan, in parallel with the InvoiceHub foundation.

```mermaid
gantt
    title The library ships to PyPI at the end of week 5
    dateFormat  X
    axisFormat  W%s
    section Weeks 3–6
    1:1 core (model, normalization, reference pass, scoring, generator)  :2, 3
    Grouped payments (1:N, N:1, subset-sum, assignment, properties)      :3, 4
    Bindings and PyPI (PyO3, stubs, Arrow, wheels, 0.1.0)                :4, 5
    Benchmarks and demo (README, docs, InvoiceHub, LinkedIn)             :5, 6
    Gate: 0.1.0 published on PyPI                                         :milestone, 5, 0
```

If week 4 runs long, 0.1.0 ships with 1:1 and 1:N only, and N:1 moves to 0.2.0.

**Open decisions**

- [x] Reserve the name by publishing an empty 0.0.1 on PyPI and crates.io (done 2026-11-24)
- [ ] Default scoring weights: tune them with the generator data. With the current defaults, a payment without a reference signal can score at most 0.55, below the 0.60 suggest threshold, and an amount at the tolerance limit scores 0. For groups the same ceiling applies: a group found only by counterparty has no reference signal and scores at most 0.55 under the defaults, so the counterparty passes only produce matches for a partly mentioned group or with custom weights or thresholds
- [x] Percentage amount tolerance: `MatchConfig.amount_tolerance_bps`, in basis points of the invoiced amount and combined with the absolute tolerance by taking the larger limit (done 2026-11-28)
- [x] Decide whether a match with only a partial (misspelled) reference may be `auto` or must stay `suggested`. Decided 2026-11-30: a 1:1 match whose reference signal is above 0 and below 1 is never `auto`; it is `suggested` (step 7; for example invoice INV-2024-001 and reference INV-2024-010). Measured on the 0.1.0a6 engine with the benchmark generator (3 seeds x 100,000 payments x 2 datasets): about 4 % of `auto` matches rested on a misspelled reference and all were correct on the standard data; with 10 % of the paid invoices removed from the open set there were 31 wrong `auto` matches per 600,000 payments, all from a misspelled reference and all with a name signal of 0.90 or more, so a name rule would not have removed them. The cost is about 3 points of auto rate at a 5 % typo rate (76.0 to 72.8 % on one-to-one data, 70.0 to 67.1 % on mixed data)
- [ ] The success metric "Payments matched as `auto` ≥ 85 %" is not met. Measured with the published 0.1.0a7 on the benchmark data (generator of `benchmarks/`, tolerance of 300 minor units, 10,000 to 1,000,000 payments, 2026-12-01): the payments inside an `auto` match are 75.53 to 75.82 % of all payments on the one-to-one dataset and 74.29 to 74.36 % on the mixed dataset; the one-scope and four-scope layouts give the same counts. Counted as `auto` matches per payment, which is what `benchmarks/results/results.json` and the accuracy test of the crate record and where a match that groups several payments counts once, the figures are 75.53 to 75.82 % and 69.54 to 69.79 %, and 69.14 % in the accuracy test (4,129 `auto` matches for 5,972 payments). The target has not been revised; whether to revise it is to be decided with real data
- [ ] Short or purely numeric invoice numbers (for example 7 or 100) can be found inside unrelated text such as an amount, a date or a word. Done 2026-11-30: a match that includes an invoice whose normalized number has fewer than 5 characters and has a reference signal is no longer `auto` unless the name signal is at least 0.85 (step 7); it is `suggested`. Still open: the number is still found inside amounts, dates and words, so the wrong pair is still proposed as `suggested`; a rule that rejects a hit inside an amount or a date was not added because it would also reject comma or slash separated lists of invoice numbers; and Jaro-Winkler gives 0.85 or more to some different names with a long common prefix (`Acme S.L.` and `Acme Servicios` score 0.857), so the name does not prove the match
- [ ] The candidate pass still scores every same-amount pair when the reference signal can matter; the partial reference search is prefiltered by character counts but remains a sliding window for the pairs that pass the filter (4,000 invoices sharing one amount in one scope take about 0.2 s)
- [ ] Candidate limit for the group search (24 is an initial estimate)
- [ ] The per-payment time budget from the risk table is not implemented; the group search is bounded by the 24-candidate and 32-subset limits instead
- [ ] Conflicts across anchors are resolved by pass order without flagging ambiguity, except where candidates share one assignment. Done for the mention-driven candidates (1:1, 1:N and N:1 by reference compete in one assignment and every row is checked for a close rival, 2026-11-28). Still open: a 1:1 match by amount against a counterparty group, and anchors inside the counterparty group passes, which assign one anchor at a time
- [x] Length limits on invoice numbers and counterparty names (done 2026-11-28), so one junk row cannot stall a batch. After normalization, an invoice number longer than 64 characters is found only when a reference holds it verbatim (no misspelled search, no truncation), and a counterparty name is compared on its first 128 characters. Rows within the limits give identical results. Measured with 50 invoices and 50 payments in one scope, 16,000-character fields, release build: misspelled long numbers 204.9 s before and 0.011 s after, long names 5.1 s before and 0.021 s after
- [x] Run time, measured in a release build on an Apple M3 Max (16 threads) with rayon: 10,000 invoices and payments take about 0.013 s, 100,000 in four partitions about 0.18 s (the 5 s target for 100,000 is met), and 400,000 rows in one scope about 0.8 s; 1,000,000 mixed payments (grouped and partial) in one scope take about 5 s. Ceilings that remain: with weights that let no-reference matches score, the candidate pass is quadratic on rows sharing an amount and the counterparty passes compare every distinct name pair; normalization of the rows runs in parallel, but the duplicate-id check, the partitioning and, through Python, the copy of the input into core structs are serial and take about half of a 1,000,000-payment run on all threads; the counterparty group passes and assignment are sequential inside a partition
- [x] The pre-release 0.1.0a1 was published on PyPI and crates.io (done 2026-11-25)
- [x] The pre-release 0.1.0a2 was published on PyPI and crates.io (done 2026-11-25)
- [x] The pre-release 0.1.0a3 was published on PyPI and crates.io (done 2026-11-27)
- [x] The pre-release 0.1.0a4 was published on PyPI and crates.io (done 2026-11-28)
- [x] The pre-release 0.1.0a5 was published on PyPI and crates.io (done 2026-11-29)
- [x] The pre-release 0.1.0a6 was published on PyPI and crates.io (done 2026-11-30)
- [x] The pre-release 0.1.0a7 was published on PyPI and crates.io (done 2026-12-01)
- [x] Speed target revised (2026-11-28): the 20× speed-up over pandas + rapidfuzz was dropped as a target, see Problem and success metrics. It was not met in any layout (release build of `main` at commit f9de1dd, the engine released as 0.1.0a3, Apple M3 Max with 16 threads, one-to-one data, machine under heavy load). On four scopes `remitmatch` on all 16 threads is 1.87×, 1.93× and 2.41× as fast as the single-threaded pandas + rapidfuzz baseline at 10,000, 100,000 and 1,000,000 payments (0.012 s, 0.089 s and 0.952 s against 0.022 s, 0.171 s and 2.293 s). On one thread it is 1.04×, 0.82× and 0.87× (0.021 s, 0.208 s and 2.636 s), and with one scope and one currency on all threads it is 1.40×, 1.00× and 1.12× (0.017 s, 0.189 s and 2.205 s against 0.024 s, 0.189 s and 2.462 s). Its peak memory is higher than the baseline's at every size. Its recall on one-to-one data is slightly lower than the baselines' (94.8 % against 94.9 % with four scopes, 94.1 to 94.3 % with one scope), and on the mixed dataset it finds more of the true groups (93.1 to 94.9 % against 88.1 to 88.5 %), but with one scope on that dataset it is 2.55× to 2.82× slower than pandas + rapidfuzz. Numbers, the pure Python baseline and caveats in `benchmarks/README.md`
- [x] License: MIT OR Apache-2.0 (dual, as is common in Rust)

## Alternatives considered

Rust with PyO3 is chosen because it's the only option that delivers the group search and the assignment at a predictable cost, an ergonomic Python API and skills that transfer to today's ecosystem (Polars, Pydantic, Ruff) at the same time.

| Alternative | Pros | Why it's rejected |
| --- | --- | --- |
| Pure Python + rapidfuzz | Faster to write; rapidfuzz is already C++ | The expensive part (indexes, groups, assignment) stays in Python and doesn't parallelize; measured on one-to-one data alone it is 1.7 to 5 times slower than this library on all threads |
| Polars without custom Rust | Vectorized, nothing to compile | 1:N and N:1 groups don't map well to dataframe operations |
| Cython or Numba | Direct Python integration | Worse ergonomics for complex data structures and less portfolio value |
| Deploy hyperswitch-reconciliation | Rust engine from a payments company, with 1:1, 1:N and N:M | A separate service with its own API and Postgres; one more thing to run for InvoiceHub, and not a library you call from Python |
| Use recon-kit from Rust | Careful design: integers, ambiguous matches go to review | 1:1 only and no tolerances, by design; groups and bindings would still have to be built |
| Reuse OpenRec | Proven Rust engine | A CLI with Lua rules, not a library; no grouped invoice payments |
| Custom Go or Rust service over HTTP | Language-independent | Network latency and extra deployment for what is a pure function |

## Risks and mitigations

The main risk is the combinatorial explosion of group search; it's bounded by design.

| Risk | Impact | Mitigation |
| --- | --- | --- |
| Combinatorial explosion in subset-sum | Unpredictable run times | `max_group_size`, candidate limit, meet-in-the-middle and a per-payment time budget |
| False positives in `auto` | Invoices wrongly marked as paid | High threshold, ambiguity margin, and never `auto` for groups with several solutions |
| Poorly calibrated weights | Too many unnecessary `suggested` matches | Calibrate with the generator and expose weights in `MatchConfig` |
| Per-platform wheels | Broken installs on some systems | `abi3`, a CI matrix with maturin-action, and an install test for every wheel |
| 4-week scope | 0.1.0 slips | Plan B from the milestones section: N:1 moves to 0.2.0 |
| Real data differs from synthetic data | Benchmarks lose credibility | Add an anonymized or public dataset before 0.2.0 |
