from fastapi import FastAPI
from fastapi.staticfiles import StaticFiles
from starlette.middleware import gzip
from pathlib import Path
from app.core.config import settings, resolve_port, resolve_hosts
from app.core.db import init_db
from app.core.error_middleware import ErrorLogMiddleware
from app.core.cache_middleware import NoCacheHTMLMiddleware
from app.core.migration_middleware import MigrationMiddleware
from app.routers import api, mcp, overview, pages, server
from app.services.dockliner_service import DockLinerService


def create_app() -> FastAPI:
    app = FastAPI(title="DockLiner", version=settings.VERSION)
    init_db()
    DockLinerService.ensure_dirs()
    app.add_middleware(ErrorLogMiddleware)
    app.add_middleware(NoCacheHTMLMiddleware)
    app.add_middleware(MigrationMiddleware)
    # Text goes out compressed. Older Starlette would also hold back live log streams, so not there.
    if "text/event-stream" in getattr(gzip, "DEFAULT_EXCLUDED_CONTENT_TYPES", ()):
        app.add_middleware(gzip.GZipMiddleware, minimum_size=1000, compresslevel=5)
    app.mount("/static", StaticFiles(directory="app/static"), name="static")
    app.include_router(pages.router)
    app.include_router(overview.router)
    app.include_router(server.router)
    app.include_router(api.router)
    app.include_router(mcp.router)
    # Dispose of failed/stale/superseded downloads in the background. Started on
    # startup (served worker only), not at import: main.py also imports the app in
    # the auto-reloader process, which must not run a second cleanup thread.
    @app.on_event("startup")
    def _start_download_janitor() -> None:
        from app.services.download_janitor import DownloadJanitor
        DownloadJanitor.start_background()

    @app.on_event("startup")
    def _record_resources() -> None:
        from app.services import resource_history
        try:
            resource_history.start()
        except Exception as e:  # DockLiner works without it
            print(f"Resource history is off: {e}")
        try:
            from app.services import alert_service
            alert_service.start()
        except Exception as e:
            print(f"Alerts are off: {e}")

    @app.on_event("startup")
    def _recover_backups() -> None:
        import threading
        from app.services.backup_service import prune_all, recover_interrupted

        def tidy() -> None:
            recover_interrupted()
            prune_all()
            from app.services.image_service import sweep
            sweep()
        threading.Thread(target=tidy, daemon=True).start()  # Docker may be slow to answer

    # Operations (build/deploy/update) run in threads of this process, so after a
    # restart none can still be running. Close any left open by the previous process
    # so the UI doesn't wait on them forever.
    @app.on_event("startup")
    def _close_interrupted_operations() -> None:
        try:
            from sqlalchemy import func
            from app.core.db import SessionLocal
            from app.models.project import OperationLog
            from app.services.jobs import FINAL
            db = SessionLocal()
            try:
                finished = db.query(OperationLog.op_key).filter(
                    OperationLog.op_key.isnot(None), OperationLog.status.in_(FINAL))
                open_ops = (db.query(OperationLog.op_key, func.min(OperationLog.project_id), func.min(OperationLog.op_type))
                            .filter(OperationLog.op_key.isnot(None), ~OperationLog.op_key.in_(finished))
                            .group_by(OperationLog.op_key).all())
                for op_key, project_id, op_type in open_ops:
                    db.add(OperationLog(project_id=project_id, op_type=op_type, op_key=op_key, status="error",
                                        line="[interrupted] DockLiner restarted while this was running; run it again"))
                db.commit()
            finally:
                db.close()
        except Exception:
            pass
    return app


app = create_app()

if __name__ == "__main__":
    import uvicorn
    port = resolve_port()
    host = resolve_hosts()[0]
    uvicorn.run("main:app", host=host, port=port, reload=True, log_level="info")
