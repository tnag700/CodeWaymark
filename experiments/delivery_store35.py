"""Local PostgreSQL transaction shared by both roles of the delivery experiment."""
from collections.abc import Callable
from typing import Literal

from psycopg import Connection
from psycopg.pq import TransactionStatus


def setup(conn: Connection, *, receiver: bool = False) -> None:
    """Create the tables in a fresh experiment database."""
    with conn.transaction():
        conn.execute("""
            CREATE TABLE inbox (
                subscriber text NOT NULL,
                operation text NOT NULL,
                payload integer NOT NULL,
                expires_at timestamptz NOT NULL DEFAULT now() + interval '1 day',
                PRIMARY KEY (subscriber, operation)
            )
        """)
        # Only inbox deduplicates. An expired key must allow a second visible effect.
        conn.execute("""
            CREATE TABLE effects (
                subscriber text NOT NULL,
                operation text NOT NULL,
                payload integer NOT NULL
            )
        """)
        if not receiver:
            conn.execute("""
                CREATE TABLE outbox (
                    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                    subscriber text NOT NULL,
                    operation text NOT NULL,
                    payload integer NOT NULL,
                    sent boolean NOT NULL DEFAULT false
                )
            """)


def apply(
    conn: Connection,
    subscriber: str,
    operation: str,
    payload: int,
    *,
    receiver: bool = False,
    before_commit: Callable[[], None] | None = None,
) -> Literal["applied", "duplicate", "conflict"]:
    """Return a result only after the transaction commits, so the caller can ACK."""
    if not conn.autocommit or conn.info.transaction_status != TransactionStatus.IDLE:
        raise ValueError("delivery requires an idle autocommit connection")

    event = (subscriber, operation, payload)
    with conn.transaction():
        claim = conn.execute(
            "INSERT INTO inbox (subscriber, operation, payload) VALUES (%s, %s, %s) "
            "ON CONFLICT (subscriber, operation) DO NOTHING",
            event,
        )
        if claim.rowcount == 0:
            # At READ COMMITTED a new statement sees the winner after a concurrent insert.
            prior = conn.execute(
                "SELECT payload FROM inbox WHERE subscriber = %s AND operation = %s",
                (subscriber, operation),
            ).fetchone()
            if prior is None:
                raise RuntimeError("inbox key disappeared during duplicate check")
            return "duplicate" if prior[0] == payload else "conflict"

        conn.execute("INSERT INTO effects (subscriber, operation, payload) VALUES (%s, %s, %s)", event)
        if not receiver:
            conn.execute("INSERT INTO outbox (subscriber, operation, payload) VALUES (%s, %s, %s)", event)
        if before_commit is not None:
            before_commit()
    return "applied"
