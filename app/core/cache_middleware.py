from fastapi import Request
from starlette.middleware.base import BaseHTTPMiddleware

class NoCacheHTMLMiddleware(BaseHTTPMiddleware):
    async def dispatch(self, request: Request, call_next):
        response = await call_next(request)
        response.headers.setdefault("X-Content-Type-Options", "nosniff")
        response.headers.setdefault("X-Frame-Options", "SAMEORIGIN")
        response.headers.setdefault("Referrer-Policy", "same-origin")
        content_type = response.headers.get("content-type", "")
        if "text/html" in content_type:
            response.headers["Cache-Control"] = "no-store, no-cache, must-revalidate, max-age=0"
            response.headers["Pragma"] = "no-cache"
            response.headers["Expires"] = "0"
        elif request.url.path.startswith("/static/") and "cache-control" not in response.headers:
            # A link made by static_url() changes with the file, so it never has to be asked
            # for again. Anything else is revalidated on every use.
            forever = "v" in request.query_params and response.status_code in (200, 304)
            response.headers["Cache-Control"] = "public, max-age=31536000, immutable" if forever else "no-cache"
        return response
