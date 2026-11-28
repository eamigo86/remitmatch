//! Invoice numbers and counterparty names beyond the length limits.

use std::time::{Duration, Instant};

use chrono::NaiveDate;
use remitmatch::{Invoice, MatchConfig, Payment, ReconciliationResult, reconcile};

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, 3, 1).unwrap()
}

fn invoice(id: &str, number: &str, amount_minor: i64, name: &str) -> Invoice {
    Invoice {
        id: id.to_owned(),
        number: number.to_owned(),
        amount_minor,
        currency: "EUR".to_owned(),
        issue_date: day(),
        due_date: day(),
        counterparty: name.to_owned(),
        scope: "main".to_owned(),
    }
}

fn payment(id: &str, amount_minor: i64, reference: &str, name: &str) -> Payment {
    Payment {
        id: id.to_owned(),
        amount_minor,
        currency: "EUR".to_owned(),
        value_date: day(),
        reference: reference.to_owned(),
        counterparty: name.to_owned(),
        scope: "main".to_owned(),
    }
}

/// Returns `len` hexadecimal digits that never repeat a short pattern.
fn digits(len: usize) -> String {
    (0..len)
        .map(|k| char::from_digit(u32::try_from((k * 7 + k / 5) % 16).unwrap(), 16).unwrap())
        .collect()
}

fn one_pair(
    number: &str,
    reference: &str,
    invoice_name: &str,
    payment_name: &str,
) -> ReconciliationResult {
    reconcile(
        &[invoice("i", number, 10_000, invoice_name)],
        &[payment("p", 10_000, reference, payment_name)],
        &MatchConfig::default(),
    )
    .unwrap()
}

#[test]
fn a_number_beyond_the_limit_is_still_found_when_the_reference_holds_it() {
    let number = format!("INV{}", digits(100));
    let result = one_pair(&number, &format!("pago {number}"), "Acme", "Acme");
    assert_eq!(result.matches.len(), 1);
    assert!((result.matches[0].breakdown.reference - 1.0).abs() < 1e-12);
}

#[test]
fn a_misspelled_number_is_found_up_to_64_characters_and_not_beyond() {
    for (len, found) in [(64, true), (65, false)] {
        let number = digits(len).to_uppercase();
        let reference = format!("pago {}X", &number[..len - 1]);
        let result = one_pair(&number, &reference, "Acme", "Acme");
        let best = result
            .matches
            .iter()
            .map(|m| m.breakdown.reference)
            .fold(0.0, f64::max);
        assert_eq!(
            best > 0.0,
            found,
            "{len} characters, reference signal {best}"
        );
    }
}

/// Returns a single-token name of `len` characters, every character from `alphabet`.
fn name(len: usize, alphabet: &str) -> String {
    alphabet.chars().cycle().take(len).collect()
}

fn name_signal(invoice_name: &str, payment_name: &str) -> f64 {
    one_pair("INV-1", "INV-1", invoice_name, payment_name).matches[0]
        .breakdown
        .name
}

#[test]
fn names_equal_in_their_first_128_characters_score_as_equal() {
    let head = name(128, "bcdfghjklm");
    assert!((name_signal(&format!("{head}aaaa"), &format!("{head}zzzzzzzz")) - 1.0).abs() < 1e-12);
}

#[test]
fn names_of_128_characters_that_differ_in_the_last_one_do_not_score_1() {
    let head = name(127, "bcdfghjklm");
    assert!(name_signal(&format!("{head}a"), &format!("{head}z")) < 1.0);
}

#[test]
fn multibyte_names_around_the_limit_are_cut_on_a_character_boundary() {
    for unit in ["ж", "日", "ß"] {
        for len in [127, 128, 129, 400] {
            let longer = unit.repeat(len);
            let head = unit.repeat(len.min(128));
            assert!(
                (name_signal(&longer, &head) - 1.0).abs() < 1e-12,
                "{unit} x {len}"
            );
        }
    }
}

#[test]
fn long_numbers_and_names_do_not_stall_a_batch() {
    // Before the limits, 30 misspelled 8,000-character numbers took about 20 s here. The bound is
    // generous because the machine may be loaded; the work now takes milliseconds.
    let rows = 30;
    let (mut invoices, mut payments) = (Vec::new(), Vec::new());
    for k in 0..rows {
        let number = format!("{k:02}{}", digits(8_000));
        let long_name = format!("{}{k}", name(8_000, "bcdfghjklm"));
        invoices.push(invoice(&format!("i{k}"), &number, 10_000 + k, &long_name));
        let reference = format!("pago {}X", &number[..number.len() - 1]);
        payments.push(payment(
            &format!("p{k}"),
            10_000 + k,
            &reference,
            &long_name,
        ));
    }
    let started = Instant::now();
    reconcile(&invoices, &payments, &MatchConfig::default()).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );
}
