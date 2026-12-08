"""Fixtures: every test gets its own freshly initialized database on a real Postgres.

The server is the one in JENNYDB_TEST_URL (default: the one `docker compose up -d`
starts). Creating and dropping databases needs a Postgres driver, which is a test
dependency only: psycopg (3) or psycopg2.
"""

import os
import secrets

import pytest

import jennydb
from jennydb import _native

ADMIN_URL = os.environ.get("JENNYDB_TEST_URL", "postgresql://jennydb:jennydb@localhost:5432/jennydb")


def _driver():
    try:
        import psycopg
        from psycopg.conninfo import make_conninfo

        def connect(conninfo):
            return psycopg.connect(conninfo, autocommit=True)

        return connect, make_conninfo
    except ImportError:
        import psycopg2
        from psycopg2.extensions import make_dsn

        def connect(conninfo):
            connection = psycopg2.connect(conninfo)
            connection.autocommit = True
            return connection

        return connect, make_dsn


class Server:
    """The test server: runs SQL as its admin and makes connection strings."""

    def __init__(self):
        self._connect, self._conninfo = _driver()
        self._admin = self._connect(ADMIN_URL)
        self._databases = []
        self._roles = []

    def sql(self, statement, database=None):
        if database is None:
            self._admin.cursor().execute(statement)
            return
        connection = self._connect(self._conninfo(ADMIN_URL, dbname=database))
        try:
            connection.cursor().execute(statement)
        finally:
            connection.close()

    def create_database(self):
        name = "jennydb_py_" + secrets.token_hex(6)
        self.sql(f"CREATE DATABASE {name}")
        self._databases.append(name)
        return name

    def url(self, database, role=None):
        if role is None:
            return self._conninfo(ADMIN_URL, dbname=database)
        return self._conninfo(ADMIN_URL, dbname=database, user=role, password=role)

    def create_role(self, attributes):
        role = "jdb_py_" + secrets.token_hex(6)
        self.sql(f"CREATE ROLE {role} LOGIN PASSWORD '{role}' {attributes}")
        self._roles.append(role)
        return role

    def close(self):
        for name in self._databases:
            self.sql(f"DROP DATABASE IF EXISTS {name} WITH (FORCE)")
        for role in self._roles:
            self.sql(f"DROP ROLE IF EXISTS {role}")
        self._admin.close()


@pytest.fixture(scope="session")
def server():
    if os.environ.get("JENNYDB_SKIP_PG") == "1":
        pytest.skip("JENNYDB_SKIP_PG=1")
    server = Server()
    yield server
    server.close()


@pytest.fixture(autouse=True)
def _clean_environment(monkeypatch):
    for name in list(os.environ):
        if name.startswith("JENNYDB_") and name != "JENNYDB_TEST_URL":
            monkeypatch.delenv(name)


@pytest.fixture
def empty_url(server):
    """A database that `jennydb init` has not seen."""
    return server.url(server.create_database())


@pytest.fixture
def database(server):
    """The name of a fresh, initialized database."""
    name = server.create_database()
    _native._init(server.url(name))
    return name


@pytest.fixture
def url(server, database):
    """Connection string of the fresh database, as its owner."""
    return server.url(database)


@pytest.fixture
def db(url):
    """The fresh database, opened as agent a17. The owner may do anything, including
    merging into main, which stands in for the merge worker in these tests."""
    return jennydb.connect(url, agent="a17", model="test-model", session="s1")


@pytest.fixture
def agent_url(server, database):
    """Connection string of an ordinary agent role on the fresh database."""
    role = server.create_role("IN ROLE jennydb_agent")
    return server.url(database, role)
