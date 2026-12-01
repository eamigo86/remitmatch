//! Property tests: structural invariants of `reconcile` on small adversarial inputs.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use common::{Noise, generate};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use remitmatch::{
    Invoice, MatchConfig, MatchKind, MatchStatus, Payment, ReconciliationResult, reconcile,
};

const SCOPES: [&str; 2] = ["a", "b"];
const CURRENCIES: [&str; 3] = ["EUR", "eur", "USD"];
const NAMES: [&str; 4] = ["Acme S.L.", "ACME", "José Pérez", "Beta Corp"];
const NOISE_TOKENS: [&str; 5] = ["TRANSFER", "pago", "x1", "12", "-"];

fn day(offset: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + Days::new(u64::from(offset))
}

type InvoiceRaw = (usize, usize, i64, usize, u32, usize);
type PaymentRaw = (usize, usize, i64, Vec<usize>, bool, u32, usize);

fn invoice_from(index: usize, raw: InvoiceRaw) -> Invoice {
    let (scope, currency, amount_minor, number, due, name) = raw;
    Invoice {
        id: format!("i{index}"),
        number: if number > 12 {
            String::new()
        } else {
            format!("INV-{number}")
        },
        amount_minor,
        currency: CURRENCIES[currency].to_owned(),
        issue_date: day(due),
        due_date: day(due),
        counterparty: NAMES[name].to_owned(),
        scope: SCOPES[scope].to_owned(),
    }
}

fn payment_from(index: usize, raw: PaymentRaw) -> Payment {
    let (scope, currency, amount_minor, tokens, glued, date, name) = raw;
    let parts: Vec<String> = tokens
        .into_iter()
        .map(|t| {
            if t <= 12 {
                format!("INV-{t}")
            } else {
                NOISE_TOKENS[t - 13].to_owned()
            }
        })
        .collect();
    Payment {
        id: format!("p{index}"),
        amount_minor,
        currency: CURRENCIES[currency].to_owned(),
        value_date: day(date),
        reference: parts.join(if glued { "" } else { " " }),
        counterparty: NAMES[name].to_owned(),
        scope: SCOPES[scope].to_owned(),
    }
}

fn config_strategy() -> impl Strategy<Value = MatchConfig> {
    let weights = prop_oneof![
        Just(None),
        (0.0..=1.0f64, 0.0..=1.0f64, 0.0..=1.0f64, 0.0..=1.0f64).prop_map(Some),
    ];
    // Amounts are at most 40, so a percentage only matters from 250 basis points up.
    let bps = prop_oneof![Just(0i64), 0..=9_999i64, 250..=3_000i64];
    (
        (0..=5i64, bps),
        0..=60u32,
        0.0..=1.0f64,
        0.0..=1.0f64,
        0.0..0.2f64,
        weights,
        0..=4usize,
    )
        .prop_map(
            |((tolerance, bps), window, a, b, margin, weights, max_group_size)| {
                let mut config = MatchConfig {
                    amount_tolerance_minor: tolerance,
                    amount_tolerance_bps: bps,
                    date_window_days: window,
                    max_group_size,
                    auto_threshold: a.max(b),
                    suggest_threshold: a.min(b),
                    ambiguity_margin: margin,
                    ..MatchConfig::default()
                };
                if let Some((r, am, n, d)) = weights {
                    // The reference weight is shifted so the sum is always positive.
                    config.weights = [
                        ("reference", r + 0.01),
                        ("amount", am),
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

fn input_strategy() -> impl Strategy<Value = (Vec<Invoice>, Vec<Payment>, MatchConfig)> {
    let invoice = (
        0..2usize,
        0..3usize,
        -2..=40i64,
        0..=13usize,
        0..90u32,
        0..4usize,
    );
    let payment = (
        0..2usize,
        0..3usize,
        -2..=40i64,
        prop::collection::vec(0..=17usize, 0..=3),
        any::<bool>(),
        0..90u32,
        0..4usize,
    );
    (
        prop::collection::vec(invoice, 0..=12),
        prop::collection::vec(payment, 0..=12),
        config_strategy(),
    )
        .prop_map(|(invoices, payments, config)| {
            (
                invoices
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| invoice_from(i, r))
                    .collect(),
                payments
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| payment_from(i, r))
                    .collect(),
                config,
            )
        })
}

/// Returns whether the match names an invoice by a normalized number of 1 to 4 characters
/// while its name signal stays below 0.85, which must never be `auto`.
fn rests_on_short_number(invoices: &BTreeMap<&str, &Invoice>, m: &remitmatch::Match) -> bool {
    let short = m.invoice_ids.iter().any(|id| {
        let number: Vec<char> = invoices[id.as_str()]
            .number
            .chars()
            .filter(|&c| c != '-' && !c.is_whitespace())
            .collect();
        (1..5).contains(&number.len())
    });
    short && m.breakdown.reference > 0.0 && m.breakdown.name + 1e-9 < 0.85
}

/// Returns whether the match is 1:1 and its reference signal is strictly between 0 and 1,
/// which can only come from the misspelled search and must never be `auto`.
fn rests_on_misspelled_reference(m: &remitmatch::Match) -> bool {
    m.kind == MatchKind::OneToOne && m.breakdown.reference > 0.0 && m.breakdown.reference < 1.0
}

/// Checks every structural invariant of one run.
fn check(
    invoices: &[Invoice],
    payments: &[Payment],
    config: &MatchConfig,
    result: &ReconciliationResult,
) -> Result<(), TestCaseError> {
    let invoice_by_id: BTreeMap<&str, &Invoice> =
        invoices.iter().map(|i| (i.id.as_str(), i)).collect();
    let payment_by_id: BTreeMap<&str, &Payment> =
        payments.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut seen_invoices = BTreeSet::new();
    let mut seen_payments = BTreeSet::new();
    for m in &result.matches {
        let expected_kind = match (m.payment_ids.len(), m.invoice_ids.len()) {
            (1, 1) => MatchKind::OneToOne,
            (1, _) => MatchKind::OneToMany,
            (_, 1) => MatchKind::ManyToOne,
            sizes => return Err(TestCaseError::fail(format!("bad group shape {sizes:?}"))),
        };
        prop_assert_eq!(m.kind, expected_kind);
        match m.kind {
            MatchKind::OneToOne => {}
            MatchKind::OneToMany => {
                prop_assert!((2..=config.max_group_size).contains(&m.invoice_ids.len()));
            }
            MatchKind::ManyToOne => {
                prop_assert!((2..=config.max_group_size).contains(&m.payment_ids.len()));
            }
        }
        let mut payment_sum = 0_i128;
        let mut invoice_sum = 0_i128;
        for pid in &m.payment_ids {
            prop_assert!(
                seen_payments.insert(pid.as_str()),
                "payment {pid} matched twice"
            );
            let p = payment_by_id[pid.as_str()];
            prop_assert!(p.amount_minor > 0);
            payment_sum += i128::from(p.amount_minor);
            for iid in &m.invoice_ids {
                let i = invoice_by_id[iid.as_str()];
                prop_assert_eq!(&p.scope, &i.scope);
                prop_assert!(p.currency.eq_ignore_ascii_case(&i.currency));
            }
        }
        for iid in &m.invoice_ids {
            prop_assert!(
                seen_invoices.insert(iid.as_str()),
                "invoice {iid} matched twice"
            );
            let i = invoice_by_id[iid.as_str()];
            prop_assert!(i.amount_minor > 0);
            invoice_sum += i128::from(i.amount_minor);
        }
        let percentage = invoice_sum as u128 * config.amount_tolerance_bps as u128 / 10_000;
        let limit = percentage.max(config.amount_tolerance_minor as u128);
        prop_assert!(payment_sum.abs_diff(invoice_sum) <= limit);
        prop_assert_eq!(i128::from(m.residual_minor), payment_sum - invoice_sum);
        let keys: Vec<&str> = m.breakdown.iter().map(|(name, _)| name).collect();
        prop_assert_eq!(keys, vec!["amount", "date", "name", "reference"]);
        prop_assert!((0.0..=1.0).contains(&m.score));
        prop_assert!(m.breakdown.iter().all(|(_, v)| (0.0..=1.0).contains(&v)));
        prop_assert!(m.score >= config.suggest_threshold - 1e-9);
        if m.status == MatchStatus::Auto {
            prop_assert!(m.score >= config.auto_threshold - 1e-9);
            prop_assert!(
                !rests_on_short_number(&invoice_by_id, m),
                "auto match on a short number without a corroborating name: {m:?}"
            );
            prop_assert!(
                !rests_on_misspelled_reference(m),
                "auto 1:1 match on a misspelled reference: {m:?}"
            );
        }
    }
    for id in &result.unmatched_payments {
        prop_assert!(
            seen_payments.insert(id.as_str()),
            "payment {id} both matched and unmatched"
        );
    }
    for id in &result.unmatched_invoices {
        prop_assert!(
            seen_invoices.insert(id.as_str()),
            "invoice {id} both matched and unmatched"
        );
    }
    prop_assert_eq!(seen_payments.len(), payments.len());
    prop_assert_eq!(seen_invoices.len(), invoices.len());
    prop_assert!(result.matches.windows(2).all(|w| w[0].score >= w[1].score));
    Ok(())
}

/// Draws a fixed number of adversarial inputs and proves the group invariants are not vacuous.
#[test]
fn adversarial_inputs_produce_both_group_kinds() {
    let mut runner = TestRunner::deterministic();
    let strategy = input_strategy();
    let (mut one_to_many, mut many_to_one) = (0, 0);
    for _ in 0..3000 {
        let (invoices, payments, config) = strategy.new_tree(&mut runner).unwrap().current();
        for m in reconcile(&invoices, &payments, &config).unwrap().matches {
            one_to_many += usize::from(m.kind == MatchKind::OneToMany);
            many_to_one += usize::from(m.kind == MatchKind::ManyToOne);
        }
    }
    assert!(one_to_many > 0, "no 1:N matches in 3000 cases");
    assert!(many_to_one > 0, "no N:1 matches in 3000 cases");
}

/// Proves the short-number invariant is not vacuous: the generators produce matches that
/// rest on a short number with an uncorroborating name, and none of them is `auto`.
#[test]
fn adversarial_inputs_exercise_the_short_number_rule() {
    let mut runner = TestRunner::deterministic();
    let strategy = input_strategy();
    let (mut blocked, mut corroborated_auto) = (0, 0);
    for _ in 0..3000 {
        let (invoices, payments, config) = strategy.new_tree(&mut runner).unwrap().current();
        let by_id: BTreeMap<&str, &Invoice> = invoices.iter().map(|i| (i.id.as_str(), i)).collect();
        for m in reconcile(&invoices, &payments, &config).unwrap().matches {
            if rests_on_short_number(&by_id, &m) {
                blocked += 1;
                assert_ne!(m.status, MatchStatus::Auto, "{m:?}");
            } else if m.status == MatchStatus::Auto && m.breakdown.reference > 0.0 {
                corroborated_auto += 1;
            }
        }
    }
    assert!(
        blocked > 0,
        "no short-number match without a name in 3000 cases"
    );
    assert!(
        corroborated_auto > 0,
        "no auto match on a reference in 3000 cases"
    );
}

/// Proves the misspelled-reference invariant is not vacuous: the generators produce accepted
/// 1:1 matches on a misspelled reference, none of them is `auto`, and `auto` 1:1 matches on an
/// exact reference still occur.
#[test]
fn adversarial_inputs_exercise_the_misspelled_reference_rule() {
    let mut runner = TestRunner::deterministic();
    let strategy = input_strategy();
    let (mut misspelled, mut exact_auto) = (0, 0);
    for _ in 0..3000 {
        let (invoices, payments, config) = strategy.new_tree(&mut runner).unwrap().current();
        for m in reconcile(&invoices, &payments, &config).unwrap().matches {
            if rests_on_misspelled_reference(&m) {
                misspelled += 1;
                assert_ne!(m.status, MatchStatus::Auto, "{m:?}");
            } else if m.kind == MatchKind::OneToOne
                && m.status == MatchStatus::Auto
                && m.breakdown.reference == 1.0
            {
                exact_auto += 1;
            }
        }
    }
    assert!(misspelled > 0, "no misspelled 1:1 match in 3000 cases");
    assert!(
        exact_auto > 0,
        "no auto 1:1 match on an exact reference in 3000 cases"
    );
}

proptest! {
    // No persistence file: integration tests have no lib.rs for proptest to place it next to.
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn invariants_hold_on_adversarial_inputs((invoices, payments, config) in input_strategy()) {
        let result = reconcile(&invoices, &payments, &config);
        prop_assert!(result.is_ok(), "{result:?}");
        let result = result.unwrap();
        check(&invoices, &payments, &config, &result)?;
        prop_assert_eq!(Ok(result), reconcile(&invoices, &payments, &config));
    }
}

/// Percentage amount tolerance with no effect: amounts are at most 40 and groups at most 4
/// rows, so 62 basis points of an invoiced amount is always below 1 and rounds down to 0.
/// The search still looks further than the exact limit, and must give the result of a
/// configuration without a percentage.
fn zero_percentage_input() -> impl Strategy<Value = (Vec<Invoice>, Vec<Payment>, MatchConfig, i64)>
{
    (input_strategy(), 0..=62i64)
        .prop_map(|((invoices, payments, config), bps)| (invoices, payments, config, bps))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_percentage_limit_that_rounds_to_zero_changes_nothing(
        (invoices, payments, config, bps) in zero_percentage_input()
    ) {
        let off = MatchConfig { amount_tolerance_bps: 0, ..config.clone() };
        let on = MatchConfig { amount_tolerance_bps: bps, ..config };
        prop_assert_eq!(
            reconcile(&invoices, &payments, &on),
            reconcile(&invoices, &payments, &off)
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn invariants_hold_on_generated_datasets(seed in any::<u64>()) {
        let data = generate(seed, 60, &Noise::realistic());
        let config = MatchConfig { amount_tolerance_minor: 300, ..MatchConfig::default() };
        let result = reconcile(&data.invoices, &data.payments, &config).unwrap();
        check(&data.invoices, &data.payments, &config, &result)?;
    }
}
