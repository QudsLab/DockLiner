import sys
import time

from sqlalchemy import ForeignKeyConstraint, String as _String, Table, Text, TypeDecorator, create_engine, event
from sqlalchemy.exc import OperationalError
from sqlalchemy.ext.compiler import compiles
from sqlalchemy.orm import sessionmaker, declarative_base

from app.core.config import settings, build_database_url, resolve_db_mode

# The models were written for SQLite, which has no text limits and does not enforce foreign keys.
# A database server gets the same freedom: rows of a deleted project or token stay readable.
MAX_STRING = 512


class String(TypeDecorator):
    """A short text. SQLite takes any length; a database server refuses one that is too long, so it is cut."""
    impl = _String
    cache_ok = True

    def process_bind_param(self, value, dialect):
        if isinstance(value, str) and dialect.name != "sqlite":
            return value[:self.impl.length or MAX_STRING]
        return value


@event.listens_for(Table, "before_create")
def _any_letter(table, connection, **kw):
    """Bangla and emoji too, whatever the database was created with."""
    if connection.dialect.name == "mysql":
        table.kwargs["mysql_charset"] = "utf8mb4"


@compiles(_String, "mysql")
def _mysql_string(type_, compiler, **kw):
    return f"VARCHAR({type_.length or MAX_STRING})"


@compiles(Text, "mysql")
def _mysql_text(type_, compiler, **kw):
    return "LONGTEXT"


@compiles(ForeignKeyConstraint, "mysql")
@compiles(ForeignKeyConstraint, "postgresql")
def _no_foreign_key(constraint, compiler, **kw):
    return None


def make_engine(url: str, **kwargs):
    if str(url).startswith("sqlite"):
        kwargs.setdefault("connect_args", {"check_same_thread": False})
    else:
        # Servers close idle connections; ask before using an old one.
        kwargs = {"pool_pre_ping": True, "pool_recycle": 1800, "pool_size": 10, "max_overflow": 20, **kwargs}
        if str(url).startswith("mysql"):
            kwargs.setdefault("connect_args", {"charset": "utf8mb4", "connect_timeout": 8})
        else:
            kwargs.setdefault("connect_args", {"connect_timeout": 8})
    return create_engine(url, **kwargs)


DATABASE_URL = build_database_url()
MODE = resolve_db_mode()

engine = make_engine(DATABASE_URL)
SessionLocal = sessionmaker(bind=engine, autoflush=False, autocommit=False)
Base = declarative_base()

# Module-level pending migration ops. Populated by init_db() if schema drift is detected.
PENDING_MIGRATION_OPS = []

def get_db():
    db = SessionLocal()
    try:
        yield db
    finally:
        db.close()


def _wait_for_server() -> None:
    """After a reboot the database server may come up later than DockLiner, so it is waited for."""
    if engine.dialect.name == "sqlite":
        return
    told = 0.0
    while True:
        try:
            engine.connect().close()
            return
        except OperationalError as e:
            code = e.orig.args[0] if getattr(e, "orig", None) and e.orig.args else None
            refused = code in (1044, 1045, 1049)  # wrong user, password or name: waiting is no use
            if refused or time.monotonic() - told > 60:
                told = time.monotonic()
                print(f"[DockLiner] The database does not answer: {e.orig}\n"
                      "[DockLiner] Fix DOCKLINER_DB_LIVE_* in .env, or go back to the local file with: python3 -m app.cli use-local-db",
                      file=sys.stderr, flush=True)
            if refused:
                raise
            time.sleep(2)


def init_db():
    # Import all models so they register with Base metadata before create_all
    from app.models.project import Project, Deployment, AccessToken, HealthCheck, Metric, AuditLog, Webhook, Notification, GithubCache, SavedOrg, Download, ErrorLog  # noqa
    # Only auto-init a completely blank DB; migrations handle existing DB drift.
    from app.services.migration_service import MigrationService
    global PENDING_MIGRATION_OPS
    _wait_for_server()
    PENDING_MIGRATION_OPS.clear()
    if MigrationService.auto_init_blank(Base):
        return
    PENDING_MIGRATION_OPS.extend(MigrationService.diff_schema(Base))
