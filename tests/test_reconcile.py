"""Tests for reconcile through the Python API."""

import os
import signal
import warnings
from concurrent.futures import ThreadPoolExecutor
from datetime import date

import pytest
from remitmatch import (
    Invoice,
    MatchConfig,
    MatchKind,
    MatchStatus,
    Payment,
    ReconciliationResult,
    reconcile,
)

DAY = date(2024, 1, 10)


def inv(id: str, number: str, amount_minor: int) -> Invoice:
    """Build an invoice for Acme in the main scope.

    Args:
        id: Invoice identifier.
        number: Invoice number searched for in references.
        amount_minor: Amount in minor units.

    Returns:
        The invoice.
    """
    return Invoice(id, number, amount_minor, "EUR", DAY, DAY, "Acme S.L.", "main")


def pay(id: str, amount_minor: int, reference: str) -> Payment:
    """Build a payment from Acme in the main scope.

    Args:
        id: Payment identifier.
        amount_minor: Amount in minor units.
        reference: Remittance reference.

    Returns:
        The payment.
    """
    return Payment(id, amount_minor, "EUR", DAY, reference, "ACME", "main")


def test_one_to_one_match() -> None:
    """A payment that names one invoice with the same amount is an automatic 1:1 match."""
    result = reconcile([inv("i1", "INV-1", 10_000)], [pay("p1", 10_000, "Payment INV-1")])
    assert len(result.matches) == 1
    match = result.matches[0]
    assert match.kind is MatchKind.ONE_TO_ONE
    assert match.status is MatchStatus.AUTO
    assert match.payment_ids == ("p1",)
    assert match.invoice_ids == ("i1",)
    assert match.residual_minor == 0
    assert set(match.breakdown) == {"reference", "amount", "name", "date"}
    assert 0.9 <= match.score <= 1.0
    assert result.unmatched_payments == []
    assert result.unmatched_invoices == []


def test_one_to_many_match() -> None:
    """One payment that names two invoices adding up to it is a 1:N match."""
    result = reconcile(
        [inv("i1", "INV-1", 6_000), inv("i2", "INV-2", 4_000)],
        [pay("p1", 10_000, "INV-2 INV-1")],
    )
    assert len(result.matches) == 1
    match = result.matches[0]
    assert match.kind is MatchKind.ONE_TO_MANY
    assert match.status is MatchStatus.AUTO
    assert match.payment_ids == ("p1",)
    assert match.invoice_ids == ("i1", "i2")


def test_many_to_one_match() -> None:
    """Two payments that name one invoice and add up to it are an N:1 match."""
    result = reconcile(
        [inv("i1", "INV-1", 10_000)],
        [pay("p1", 4_000, "INV-1"), pay("p2", 6_000, "INV-1")],
    )
    assert len(result.matches) == 1
    match = result.matches[0]
    assert match.kind is MatchKind.MANY_TO_ONE
    assert match.payment_ids == ("p1", "p2")
    assert match.invoice_ids == ("i1",)


def test_short_invoice_number_is_auto_only_with_a_matching_name() -> None:
    """A number of fewer than five characters needs the counterparty to be an automatic match."""
    invoice = inv("i1", "3", 10_000)
    unrelated = Payment("p1", 10_000, "EUR", DAY, "CUOTA 3 MARZO", "Martinez Lopez SL", "main")
    same = pay("p1", 10_000, "CUOTA 3 MARZO")
    (suggested,) = reconcile([invoice], [unrelated]).matches
    (auto,) = reconcile([invoice], [same]).matches
    assert suggested.status is MatchStatus.SUGGESTED
    assert suggested.breakdown["reference"] == 1.0
    assert auto.status is MatchStatus.AUTO


def test_unmatched_ids_keep_input_order() -> None:
    """Rows with no acceptable candidate are listed in input order."""
    result = reconcile(
        [inv("i1", "INV-1", 10_000), inv("i2", "INV-2", 777), inv("i3", "INV-3", 888)],
        [pay("p1", 10_000, "INV-1"), pay("p2", 1, "unrelated")],
    )
    assert result.unmatched_payments == ["p2"]
    assert result.unmatched_invoices == ["i2", "i3"]


def test_tuples_and_lists_are_accepted() -> None:
    """Inputs may be lists or tuples and give the same result."""
    invoices = [inv("i1", "INV-1", 10_000)]
    payments = [pay("p1", 10_000, "INV-1")]
    assert reconcile(tuple(invoices), tuple(payments)) == reconcile(invoices, payments)


def test_default_config_equals_explicit_default() -> None:
    """Omitting the config or passing None equals passing MatchConfig()."""
    invoices = [inv("i1", "INV-1", 6_000), inv("i2", "INV-2", 4_000)]
    payments = [pay("p1", 10_000, "INV-1 INV-2")]
    expected = reconcile(invoices, payments, MatchConfig())
    assert reconcile(invoices, payments) == expected
    assert reconcile(invoices, payments, None) == expected
    assert reconcile(invoices, payments, config=MatchConfig()) == expected


def test_custom_config_changes_the_outcome() -> None:
    """A tolerance lets a group with a bank fee match and reports the residual."""
    invoices = [inv("i1", "INV-1", 6_000), inv("i2", "INV-2", 4_000)]
    payments = [pay("p1", 9_970, "INV-1 INV-2")]
    assert reconcile(invoices, payments).matches == []
    result = reconcile(invoices, payments, MatchConfig(amount_tolerance_minor=150))
    assert len(result.matches) == 1
    assert result.matches[0].kind is MatchKind.ONE_TO_MANY
    assert result.matches[0].residual_minor == -30


def test_empty_input() -> None:
    """Empty sequences give an empty result."""
    assert reconcile([], []) == ReconciliationResult([], [], [])
    assert reconcile([inv("i1", "INV-1", 1)], []).unmatched_invoices == ["i1"]
    assert reconcile([], [pay("p1", 1, "x")]).unmatched_payments == ["p1"]


def test_extreme_amounts_do_not_crash() -> None:
    """Amounts at the edge of i64 are handled without wrapping or crashing."""
    top = 2**63 - 1
    result = reconcile([inv("i1", "INV-1", top)], [pay("p1", top, "INV-1")])
    assert len(result.matches) == 1
    assert result.matches[0].residual_minor == 0


def test_duplicate_ids_raise_value_error() -> None:
    """A repeated id on either side is a ValueError with the core message."""
    with pytest.raises(ValueError, match="duplicate invoice id: i1"):
        reconcile([inv("i1", "INV-1", 1), inv("i1", "INV-2", 2)], [])
    with pytest.raises(ValueError, match="duplicate payment id: p1"):
        reconcile([], [pay("p1", 1, "a"), pay("p1", 2, "b")])


def test_invalid_config_raises_value_error() -> None:
    """A configuration the core rejects is a ValueError."""
    for bps in (-1, 10_000):
        with pytest.raises(ValueError, match="amount_tolerance_bps"):
            reconcile([], [], MatchConfig(amount_tolerance_bps=bps))
    reconcile([], [], MatchConfig(amount_tolerance_bps=0))
    reconcile([], [], MatchConfig(amount_tolerance_bps=9_999))
    with pytest.raises(ValueError, match="invalid configuration"):
        reconcile([], [], MatchConfig(auto_threshold=2.0))
    with pytest.raises(ValueError, match="invalid configuration"):
        reconcile([], [], MatchConfig(weights={"unknown": 1.0}))


def test_percentage_tolerance_matches_up_to_its_limit() -> None:
    """One percent of the invoice, 1,000 of 100,000, is accepted and one more is not."""
    invoices = [inv("i1", "INV-1", 100_000)]
    config = MatchConfig(amount_tolerance_bps=100)
    result = reconcile(invoices, [pay("p1", 99_000, "INV-1")], config)
    assert len(result.matches) == 1
    assert result.matches[0].residual_minor == -1_000
    assert result.matches[0].breakdown["amount"] == 0.0
    assert not reconcile(invoices, [pay("p1", 98_999, "INV-1")], config).matches
    assert not reconcile(invoices, [pay("p1", 99_000, "INV-1")]).matches


def test_percentage_tolerance_of_a_group_uses_the_sum_of_its_invoices() -> None:
    """A payment 100 under two invoices that add up to 10,000 matches at one percent."""
    invoices = [inv("i1", "INV-1", 6_000), inv("i2", "INV-2", 4_000)]
    config = MatchConfig(amount_tolerance_bps=100)
    result = reconcile(invoices, [pay("p1", 9_900, "INV-1 INV-2")], config)
    assert [m.kind for m in result.matches] == [MatchKind.ONE_TO_MANY]
    assert not reconcile(invoices, [pay("p1", 9_899, "INV-1 INV-2")], config).matches


@pytest.mark.parametrize("bad", [None, 5, "text", {"i1": 1}, {inv("i1", "INV-1", 1)}])
def test_invoices_must_be_a_sequence_of_invoices(bad: object) -> None:
    """Anything but a sequence of Invoice objects raises TypeError.

    Args:
        bad: A value that is not a sequence of invoices.
    """
    with pytest.raises(TypeError):
        reconcile(bad, [])  # type: ignore[arg-type]


@pytest.mark.parametrize("bad", [None, 5, "text", {"p1": 1}])
def test_payments_must_be_a_sequence_of_payments(bad: object) -> None:
    """Anything but a sequence of Payment objects raises TypeError.

    Args:
        bad: A value that is not a sequence of payments.
    """
    with pytest.raises(TypeError):
        reconcile([], bad)  # type: ignore[arg-type]


def test_wrong_element_and_config_types_raise_type_error() -> None:
    """Elements of the wrong class and a non-MatchConfig config raise TypeError."""
    with pytest.raises(TypeError):
        reconcile([pay("p1", 1, "x")], [])  # type: ignore[list-item]
    with pytest.raises(TypeError):
        reconcile([], [inv("i1", "INV-1", 1)])  # type: ignore[list-item]
    with pytest.raises(TypeError):
        reconcile([], [], {"amount_tolerance_minor": 1})  # type: ignore[arg-type]


def test_concurrent_calls_agree() -> None:
    """Many threads can reconcile at once and all get the single-threaded result."""
    invoices = [inv(f"i{n}", f"INV-{n}", 1_000 + n) for n in range(60)]
    payments = [pay(f"p{n}", 1_000 + n, f"INV-{n}") for n in range(60)]
    expected = reconcile(invoices, payments)
    assert len(expected.matches) == 60
    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(lambda _: reconcile(invoices, payments), range(32)))
    assert all(result == expected for result in results)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_a_forked_child_can_reconcile_after_the_parent_did() -> None:
    """A child forked after the parent used reconcile finishes a multi-scope run.

    The parent's worker threads do not exist in the child, so the child must not wait for
    them. Only this order is covered: forking before the parent's first call is not possible
    inside one pytest process.
    """
    scopes = 8
    invoices = [
        Invoice(f"i{n}", f"INV-{n}", 1_000 + n, "EUR", DAY, DAY, "Acme S.L.", f"s{n % scopes}")
        for n in range(200)
    ]
    payments = [
        Payment(f"p{n}", 1_000 + n, "EUR", DAY, f"INV-{n}", "ACME", f"s{n % scopes}")
        for n in range(200)
    ]
    assert len(reconcile(invoices, payments).matches) == 200
    with warnings.catch_warnings():
        # Python warns about forking a multi-threaded process; the child only runs reconcile.
        warnings.simplefilter("ignore", DeprecationWarning)
        pid = os.fork()
    if pid == 0:
        code = 1
        try:
            signal.alarm(20)
            code = 0 if len(reconcile(invoices, payments).matches) == 200 else 3
        finally:
            os._exit(code)
    _, status = os.waitpid(pid, 0)
    assert os.WIFEXITED(status), f"the child was killed by signal {os.WTERMSIG(status)}"
    assert os.WEXITSTATUS(status) == 0


def test_misspelled_reference_is_suggested_and_the_exact_one_is_auto() -> None:
    """A 1:1 match that rests on a misspelled invoice number is suggested, never auto."""
    invoice = inv("i1", "INV-2024-001", 10_000)
    (misspelled,) = reconcile([invoice], [pay("p1", 10_000, "INV-2024-010")]).matches
    (exact,) = reconcile([invoice], [pay("p1", 10_000, "INV-2024-001")]).matches
    assert 0.0 < misspelled.breakdown["reference"] < 1.0
    assert misspelled.status is MatchStatus.SUGGESTED
    assert exact.breakdown["reference"] == 1.0
    assert exact.status is MatchStatus.AUTO
