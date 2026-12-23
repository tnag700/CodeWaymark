"""PostgreSQL checks for the delivery experiment. The driver supplies a fresh scratch DB."""
from unittest import TestCase


def run_checks(conn):
    """Run on an idle autocommit connection with the default tuple row factory."""
    if __package__:
        from .delivery_store35 import apply, setup
    else:
        from delivery_store35 import apply, setup

    check = TestCase()
    setup(conn)
    event = ("a", "order", 7)

    def counts():
        return conn.execute(
            "SELECT (SELECT count(*) FROM inbox), (SELECT count(*) FROM effects), "
            "(SELECT count(*) FROM outbox)"
        ).fetchone()

    def interrupt():
        check.assertEqual(counts(), (1, 1, 1))
        raise InterruptedError("before commit")

    with conn.transaction(), check.assertRaises(ValueError):
        apply(conn, *event)
    with check.assertRaisesRegex(InterruptedError, "before commit"):
        apply(conn, *event, before_commit=interrupt)
    check.assertEqual(counts(), (0, 0, 0))
    check.assertEqual(apply(conn, *event), "applied")
    first = conn.execute("SELECT subscriber, operation, payload, expires_at FROM inbox").fetchone()
    check.assertEqual(first[:3], event)
    check.assertEqual(conn.execute("SELECT expires_at > now() FROM inbox").fetchone(), (True,))
    check.assertEqual(apply(conn, *event, before_commit=interrupt), "duplicate")
    check.assertEqual(apply(conn, "a", "order", 8, before_commit=interrupt), "conflict")
    check.assertEqual(conn.execute("SELECT subscriber, operation, payload, expires_at FROM inbox").fetchall(), [first])
    check.assertEqual(conn.execute("SELECT subscriber, operation, payload FROM effects").fetchall(), [event])
    check.assertEqual(conn.execute("SELECT subscriber, operation, payload, sent FROM outbox").fetchall(),
                      [(*event, False)])

    conn.execute("UPDATE inbox SET expires_at = now() - interval '1 second'")
    check.assertEqual(apply(conn, *event), "duplicate")
    conn.execute("DELETE FROM inbox WHERE expires_at <= now()")
    check.assertEqual(apply(conn, *event), "applied")
    check.assertEqual(counts(), (1, 2, 2))
    check.assertEqual(apply(conn, "b", "order", 7), "applied")
    check.assertEqual(apply(conn, "a", "other", 7), "applied")
    check.assertEqual(counts(), (3, 4, 4))

    conn.execute("CREATE SCHEMA receiver_check")
    conn.execute("SET search_path TO receiver_check")
    try:
        setup(conn, receiver=True)
        check.assertEqual(conn.execute("SELECT to_regclass('outbox')").fetchone(), (None,))
        check.assertEqual(apply(conn, *event, receiver=True), "applied")
        check.assertEqual(apply(conn, *event, receiver=True), "duplicate")
        check.assertEqual(apply(conn, "a", "order", 8, receiver=True), "conflict")
        check.assertEqual(conn.execute("SELECT subscriber, operation, payload FROM effects").fetchall(), [event])
    finally:
        conn.execute("RESET search_path")
