//! Regression lock: the exact result of `reconcile` on a fixed matrix of datasets and
//! configurations, pinned as 64-bit FNV-1a hashes of a canonical dump.
//!
//! The expected hashes were recorded from the engine before the performance work. A change
//! of any match, status, score bit, breakdown bit, residual or unmatched list changes the
//! hash of at least one case. Never edit a hash to make a test pass.

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

use common::{Dataset, Noise, generate, generate_dense};
use remitmatch::{MatchConfig, MatchKind, MatchStatus, ReconciliationResult, reconcile};

/// A dataset of the matrix.
#[derive(Clone, Copy)]
enum Data {
    /// Realistic noise: seed and invoice count.
    Realistic(u64, usize),
    /// No noise: seed and invoice count.
    Clean(u64, usize),
    /// Dense, collision-heavy data: seed and invoice count.
    Dense(u64, usize),
}

impl Data {
    /// Returns a short label for the case name.
    fn label(self) -> String {
        match self {
            Self::Realistic(seed, n) => format!("real-s{seed}-n{n}"),
            Self::Clean(seed, n) => format!("clean-s{seed}-n{n}"),
            Self::Dense(seed, n) => format!("dense-s{seed}-n{n}"),
        }
    }

    /// Generates the dataset.
    fn build(self) -> Dataset {
        match self {
            Self::Realistic(seed, n) => generate(seed, n, &Noise::realistic()),
            Self::Clean(seed, n) => generate(seed, n, &Noise::none()),
            Self::Dense(seed, n) => generate_dense(seed, n),
        }
    }
}

/// A configuration of the matrix.
#[derive(Clone, Copy)]
enum Cfg {
    /// The RFC defaults.
    Default,
    /// Amount tolerance of 300 minor units.
    Tol300,
    /// No reference weight and lowered thresholds, so counterparty matches are produced.
    NoRef,
    /// A tolerance of 100,000 minor units.
    BigTol,
    /// Groups of at most 2.
    Group2,
    /// Groups disabled.
    Group0,
    /// No ambiguity margin.
    Margin0,
    /// A date window of 0 days.
    Win0,
    /// A date window of 5 days.
    Win5,
    /// Reference-heavy weights.
    RefHeavy,
    /// Amount-heavy weights.
    AmountHeavy,
    /// Only the name signal counts.
    NameOnly,
    /// Only the date signal counts.
    DateOnly,
    /// A zero name weight.
    NoName,
    /// A zero date weight.
    NoDate,
    /// A zero amount weight.
    NoAmount,
    /// Weights that sum to 2.
    Sum2,
    /// A suggest threshold of 0.
    Thr0,
    /// A suggest threshold of 0.3.
    Thr30,
    /// A suggest threshold of 0.55.
    Thr55,
    /// Suggest and auto thresholds of 0.9.
    Thr90,
    /// Equal suggest and auto thresholds of 0.6.
    AutoEqSuggest,
    /// An ambiguity margin of 0.2.
    Margin20,
    /// An ambiguity margin larger than the suggest threshold.
    MarginHuge,
}

/// Returns the default configuration with the given weights.
fn weighted(entries: &[(&str, f64)]) -> MatchConfig {
    MatchConfig {
        weights: entries.iter().map(|&(k, v)| (k.to_owned(), v)).collect(),
        ..MatchConfig::default()
    }
}

impl Cfg {
    /// Returns a short label for the case name.
    fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Tol300 => "tol300",
            Self::NoRef => "noref",
            Self::BigTol => "bigtol",
            Self::Group2 => "group2",
            Self::Group0 => "group0",
            Self::Margin0 => "margin0",
            Self::Win0 => "win0",
            Self::Win5 => "win5",
            Self::RefHeavy => "refheavy",
            Self::AmountHeavy => "amountheavy",
            Self::NameOnly => "nameonly",
            Self::DateOnly => "dateonly",
            Self::NoName => "noname",
            Self::NoDate => "nodate",
            Self::NoAmount => "noamount",
            Self::Sum2 => "sum2",
            Self::Thr0 => "thr0",
            Self::Thr30 => "thr30",
            Self::Thr55 => "thr55",
            Self::Thr90 => "thr90",
            Self::AutoEqSuggest => "autoeq",
            Self::Margin20 => "margin20",
            Self::MarginHuge => "marginhuge",
        }
    }

    /// Builds the configuration.
    fn build(self) -> MatchConfig {
        let base = MatchConfig::default();
        match self {
            Self::Default => base,
            Self::Tol300 => MatchConfig {
                amount_tolerance_minor: 300,
                ..base
            },
            Self::NoRef => MatchConfig {
                weights: [("amount", 0.5), ("name", 0.3), ("date", 0.2)]
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
                suggest_threshold: 0.55,
                auto_threshold: 0.80,
                ..base
            },
            Self::BigTol => MatchConfig {
                amount_tolerance_minor: 100_000,
                ..base
            },
            Self::Group2 => MatchConfig {
                max_group_size: 2,
                ..base
            },
            Self::Group0 => MatchConfig {
                max_group_size: 0,
                ..base
            },
            Self::Margin0 => MatchConfig {
                ambiguity_margin: 0.0,
                ..base
            },
            Self::Win0 => MatchConfig {
                date_window_days: 0,
                ..base
            },
            Self::Win5 => MatchConfig {
                date_window_days: 5,
                ..base
            },
            Self::RefHeavy => weighted(&[
                ("reference", 0.7),
                ("amount", 0.1),
                ("name", 0.1),
                ("date", 0.1),
            ]),
            Self::AmountHeavy => weighted(&[
                ("reference", 0.1),
                ("amount", 0.7),
                ("name", 0.1),
                ("date", 0.1),
            ]),
            Self::NameOnly => weighted(&[("name", 1.0)]),
            Self::DateOnly => weighted(&[("date", 1.0)]),
            Self::NoName => weighted(&[("reference", 0.5), ("amount", 0.3), ("date", 0.2)]),
            Self::NoDate => weighted(&[("reference", 0.5), ("amount", 0.3), ("name", 0.2)]),
            Self::NoAmount => weighted(&[("reference", 0.5), ("name", 0.3), ("date", 0.2)]),
            Self::Sum2 => weighted(&[
                ("reference", 0.9),
                ("amount", 0.6),
                ("name", 0.3),
                ("date", 0.2),
            ]),
            Self::Thr0 => MatchConfig {
                suggest_threshold: 0.0,
                ..base
            },
            Self::Thr30 => MatchConfig {
                suggest_threshold: 0.3,
                ..base
            },
            Self::Thr55 => MatchConfig {
                suggest_threshold: 0.55,
                ..base
            },
            Self::Thr90 => MatchConfig {
                suggest_threshold: 0.9,
                auto_threshold: 0.9,
                ..base
            },
            Self::AutoEqSuggest => MatchConfig {
                suggest_threshold: 0.6,
                auto_threshold: 0.6,
                ..base
            },
            Self::Margin20 => MatchConfig {
                ambiguity_margin: 0.2,
                ..base
            },
            Self::MarginHuge => MatchConfig {
                ambiguity_margin: 1.5,
                ..base
            },
        }
    }
}

use Cfg::{
    AmountHeavy, AutoEqSuggest, BigTol, DateOnly, Default as Dflt, Group0, Group2, Margin0,
    Margin20, MarginHuge, NameOnly, NoAmount, NoDate, NoName, NoRef, RefHeavy, Sum2, Thr0, Thr30,
    Thr55, Thr90, Tol300, Win0, Win5,
};
use Data::{Clean, Dense, Realistic};

/// The cases: dataset, configuration and the expected hash of the canonical dump.
const CASES: &[(Data, Cfg, u64)] = &[
    (Realistic(1, 50), Dflt, 0xf26f2f1bdf1a5830),
    (Realistic(1, 50), Tol300, 0x4a3d111017f70328),
    (Realistic(1, 50), NoRef, 0x9c4e2d079cc691a8),
    (Realistic(1, 50), BigTol, 0x221d8dde2732ff7b),
    (Realistic(1, 50), Group2, 0x1440624a105cebb6),
    (Realistic(1, 50), Group0, 0xd47dfd36b2f7a19a),
    (Realistic(1, 50), Margin0, 0xf26f2f1bdf1a5830),
    (Realistic(1, 50), Win0, 0xe030d264820ec6b9),
    (Realistic(1, 50), Win5, 0x2efe89570c0c6383),
    (Realistic(2, 200), Dflt, 0x3ff950cfda301939),
    (Realistic(2, 200), Tol300, 0xc9e4bc014d349353),
    (Realistic(2, 200), NoRef, 0xbcc229643cd6d8c5),
    (Realistic(2, 200), BigTol, 0x510c47dc6952a9c9),
    (Realistic(2, 200), Margin0, 0x3ff950cfda301939),
    (Realistic(3, 600), Dflt, 0xd1d3f0ca8bfa02d8),
    (Realistic(3, 600), Tol300, 0x54b3ae39a2d66256),
    (Realistic(3, 600), NoRef, 0x1b4fafe499e17f4c),
    (Realistic(3, 600), Group2, 0xe1f9d137691f8a25),
    (Realistic(3, 600), Win5, 0x2c83529fc6510df4),
    (Realistic(4, 1500), Tol300, 0x464f610bee1904d4),
    (Realistic(4, 1500), NoRef, 0x1f7156e00b507394),
    (Realistic(4, 1500), Group0, 0x8b674a45be0c1c27),
    (Realistic(5, 3000), Dflt, 0x6a9bbb60b20a8115),
    (Realistic(5, 3000), Tol300, 0xb4c16342bb5d68ee),
    (Clean(6, 100), Dflt, 0x24e2b73e1246fdd7),
    (Clean(6, 100), Tol300, 0x24e2b73e1246fdd7),
    (Clean(6, 100), NoRef, 0x34d94d65a481d844),
    (Clean(6, 100), Win0, 0xb5667ff40b94e1a6),
    (Clean(7, 800), Dflt, 0xda0d839fba69a7de),
    (Clean(7, 800), NoRef, 0x8861d86fbf0d7e4c),
    (Clean(7, 800), Group2, 0xda0d839fba69a7de),
    (Dense(1, 50), Dflt, 0x2f69acc801c87de6),
    (Dense(1, 50), Tol300, 0x08cda0864f739745),
    (Dense(1, 50), NoRef, 0xff876c2c0cd42618),
    (Dense(1, 50), BigTol, 0x492af27f86d74fa5),
    (Dense(1, 50), Group2, 0x2f69acc801c87de6),
    (Dense(1, 50), Group0, 0xc1194daf39aa5e51),
    (Dense(1, 50), Margin0, 0x2f69acc801c87de6),
    (Dense(1, 50), Win0, 0xecabbbe045d4c9cd),
    (Dense(1, 50), Win5, 0xbaf6f020a54d0bd0),
    (Dense(2, 150), Dflt, 0x3a81611145fa4dcb),
    (Dense(2, 150), Tol300, 0xfb9cae7fd605934f),
    (Dense(2, 150), NoRef, 0xe8248b53d1bd8158),
    (Dense(2, 150), BigTol, 0x29d13ef1f6ec09f8),
    (Dense(2, 150), Group2, 0x3a81611145fa4dcb),
    (Dense(2, 150), Group0, 0x248e514cf6be622c),
    (Dense(2, 150), Margin0, 0x8a839ece12157413),
    (Dense(2, 150), Win0, 0x810b147851b7cf1e),
    (Dense(2, 150), Win5, 0x74d4423a6e40d7b0),
    (Dense(3, 400), Dflt, 0x5407e4ed5426998a),
    (Dense(3, 400), Tol300, 0xc6331abd3292bc11),
    (Dense(3, 400), NoRef, 0xf278c26ce8066d33),
    (Dense(3, 400), Margin0, 0x12e3a9d375c1894c),
    (Dense(3, 400), Win5, 0x869fc1c20002ada3),
    (Dense(4, 1000), Dflt, 0x5c413fd4afab4997),
    (Dense(4, 1000), NoRef, 0xbe98d3163805314a),
    (Dense(4, 1000), Win5, 0xad2ec5c4c0c15baf),
    (Dense(5, 2000), Dflt, 0xf6d7ec719237dc50),
    (Dense(5, 2000), Win5, 0x16bfb1fe0ed4acfe),
    (Dense(5, 2000), Win0, 0x9e456165b2f3abac),
    (Dense(2, 150), RefHeavy, 0x5e6ada0ac6cfa5a0),
    (Dense(2, 150), AmountHeavy, 0x729ae5c073349135),
    (Dense(2, 150), NameOnly, 0xc1a3fe4fed11c187),
    (Dense(2, 150), DateOnly, 0x621915ce32fe8f37),
    (Dense(2, 150), NoName, 0x1fffa6c28a691221),
    (Dense(2, 150), NoDate, 0x7e8fb12936c3c36c),
    (Dense(2, 150), NoAmount, 0xbfa262d45c614fb6),
    (Dense(2, 150), Sum2, 0x3a81611145fa4dcb),
    (Dense(3, 400), Thr0, 0xaa7bb42c3ae88792),
    (Dense(3, 400), Thr30, 0xaa7bb42c3ae88792),
    (Dense(3, 400), Thr55, 0x86f8b3a3ec547639),
    (Dense(3, 400), Thr90, 0xd8838018170e7441),
    (Dense(3, 400), AutoEqSuggest, 0xb2c6a27ed7fe17b0),
    (Dense(3, 400), Margin20, 0x9e317775ceaa8550),
    (Dense(3, 400), MarginHuge, 0x76de8916deed0ca5),
    (Realistic(2, 200), AmountHeavy, 0x70ba3dd63e905ed2),
    (Realistic(2, 200), NoName, 0x8901a6be2aeca3e9),
    (Realistic(2, 200), Thr30, 0x4acedf363fe47641),
    (Realistic(2, 200), Thr55, 0x59df817ab5edce5b),
    (Realistic(2, 200), AutoEqSuggest, 0xd94405d346648381),
    (Realistic(2, 200), MarginHuge, 0x3ff950cfda301939),
    (Realistic(3, 600), RefHeavy, 0x7269d56bf1cf7a18),
    (Realistic(3, 600), Thr0, 0xc5db269ea8886461),
    (Realistic(3, 600), Margin20, 0xd1d3f0ca8bfa02d8),
    (Dense(1, 50), Thr0, 0x24b05d676634cba0),
    (Dense(1, 50), Thr90, 0x9eefe0384702a792),
    (Dense(1, 50), MarginHuge, 0xa82c35a39e474bb1),
    (Dense(1, 50), Sum2, 0x2f69acc801c87de6),
];

/// Hashes the bytes with 64-bit FNV-1a.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Writes the canonical text of a result: one line per match with every field as exact
/// values (floats as bit patterns), then the unmatched payment and invoice ids.
fn dump(result: &ReconciliationResult) -> String {
    let mut out = String::new();
    for m in &result.matches {
        let _ = write!(
            out,
            "{:?} {:?} P[{}] I[{}] score={:016x}",
            m.kind,
            m.status,
            m.payment_ids.join(","),
            m.invoice_ids.join(","),
            m.score.to_bits()
        );
        for (key, value) in m.breakdown.iter() {
            let _ = write!(out, " {key}={:016x}", value.to_bits());
        }
        let _ = writeln!(out, " residual={}", m.residual_minor);
    }
    let _ = writeln!(
        out,
        "unmatched_payments [{}]",
        result.unmatched_payments.join(",")
    );
    let _ = writeln!(
        out,
        "unmatched_invoices [{}]",
        result.unmatched_invoices.join(",")
    );
    out
}

/// What one case produced.
struct Outcome {
    name: String,
    expected: u64,
    actual: u64,
    kinds: BTreeMap<String, usize>,
    statuses: BTreeMap<String, usize>,
}

/// Runs every case once and shares the outcomes between the tests.
fn outcomes() -> &'static [Outcome] {
    static OUTCOMES: OnceLock<Vec<Outcome>> = OnceLock::new();
    OUTCOMES.get_or_init(|| {
        CASES
            .iter()
            .map(|&(data, cfg, expected)| {
                let set = data.build();
                let result = reconcile(&set.invoices, &set.payments, &cfg.build()).unwrap();
                let mut kinds = BTreeMap::new();
                let mut statuses = BTreeMap::new();
                for m in &result.matches {
                    *kinds.entry(format!("{:?}", m.kind)).or_default() += 1;
                    *statuses.entry(format!("{:?}", m.status)).or_default() += 1;
                }
                Outcome {
                    name: format!("{}/{}", data.label(), cfg.label()),
                    expected,
                    actual: fnv1a(dump(&result).as_bytes()),
                    kinds,
                    statuses,
                }
            })
            .collect()
    })
}

#[test]
fn every_case_matches_its_recorded_hash() {
    let failed: Vec<String> = outcomes()
        .iter()
        .filter(|o| o.expected != o.actual)
        .map(|o| {
            format!(
                "{}: expected {:#018x}, got {:#018x}",
                o.name, o.expected, o.actual
            )
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} snapshot cases changed:\n{}",
        failed.len(),
        CASES.len(),
        failed.join("\n")
    );
}

#[test]
fn the_matrix_covers_every_kind_and_status() {
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut statuses: BTreeMap<String, usize> = BTreeMap::new();
    for o in outcomes() {
        for (k, n) in &o.kinds {
            *kinds.entry(k.clone()).or_default() += n;
        }
        for (s, n) in &o.statuses {
            *statuses.entry(s.clone()).or_default() += n;
        }
    }
    println!("cases: {}", outcomes().len());
    println!("matches by kind: {kinds:?}");
    println!("matches by status: {statuses:?}");
    for kind in [
        MatchKind::OneToOne,
        MatchKind::OneToMany,
        MatchKind::ManyToOne,
    ] {
        let n = kinds.get(&format!("{kind:?}")).copied().unwrap_or(0);
        assert!(n >= MIN_PER_BUCKET, "kind {kind:?} appears only {n} times");
    }
    for status in [
        MatchStatus::Auto,
        MatchStatus::Suggested,
        MatchStatus::Ambiguous,
    ] {
        let n = statuses.get(&format!("{status:?}")).copied().unwrap_or(0);
        assert!(
            n >= MIN_PER_BUCKET,
            "status {status:?} appears only {n} times"
        );
    }
}

/// Fewest matches each kind and each status must have across the matrix.
const MIN_PER_BUCKET: usize = 50;
