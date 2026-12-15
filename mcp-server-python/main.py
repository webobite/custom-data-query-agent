"""Custom Data Query server.

A small FastAPI service that answers structured, read-only queries over a CSV
dataset. The TypeScript CLI turns natural language into the structured query
with a local LLM; this server never runs model output as code. Every field it
accepts is checked against a fixed schema first.

Run locally (from this directory):
    uvicorn main:app --reload
"""

from __future__ import annotations

import hmac
import json
import logging
import os
from contextlib import asynccontextmanager
from datetime import date
from pathlib import Path
from typing import Annotated, Any, Literal

import pandas as pd
from fastapi import Depends, FastAPI, HTTPException, Request, Security, status
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import JSONResponse
from fastapi.security import APIKeyHeader
from pydantic import BaseModel, ConfigDict, Field, StringConstraints, model_validator

# --- Settings ----------------------------------------------------------------

BASE_DIR = Path(__file__).resolve().parent
DEFAULT_DATA_FILE = BASE_DIR / "data" / "sample_data.csv"

LOG_LEVEL = os.getenv("LOG_LEVEL", "INFO").upper()
logging.basicConfig(level=LOG_LEVEL, format="%(asctime)s %(levelname)s %(name)s %(message)s")
logger = logging.getLogger("query-server")

# Largest request body accepted, in bytes. Real queries are a few hundred bytes.
MAX_BODY_BYTES = 16 * 1024
MAX_LIMIT = 100
DEFAULT_LIMIT = 20
MAX_OFFSET = 100_000

TEXT_COLUMNS = ("name", "department", "role", "status")
DATE_COLUMNS = ("join_date",)
NUMERIC_COLUMNS = ("id", "project_hours")
SortField = Literal["id", "name", "department", "role", "status", "project_hours", "join_date"]


def _env_flag(name: str, default: bool) -> bool:
    value = os.getenv(name)
    if value is None:
        return default
    return value.strip().lower() in {"1", "true", "yes", "on"}


def _allowed_origins() -> list[str]:
    raw = os.getenv("ALLOWED_ORIGINS", "")
    origins = [origin.strip() for origin in raw.split(",")]
    # A wildcard is never allowed: list real origins instead.
    return [origin for origin in origins if origin and origin != "*"]


def _data_file() -> Path:
    return Path(os.getenv("DATA_FILE_PATH", str(DEFAULT_DATA_FILE)))


# --- Data loading ------------------------------------------------------------


def load_data(path: Path) -> pd.DataFrame:
    """Load and type the CSV. Raises if the file is missing or malformed."""
    df = pd.read_csv(path)
    for col in DATE_COLUMNS:
        if col in df.columns:
            df[col] = pd.to_datetime(df[col], errors="coerce")
    for col in NUMERIC_COLUMNS:
        if col in df.columns:
            df[col] = pd.to_numeric(df[col], errors="coerce")
    for col in TEXT_COLUMNS:
        if col in df.columns:
            df[col] = df[col].astype("string")
    return df


@asynccontextmanager
async def lifespan(app: FastAPI):
    path = _data_file()
    try:
        app.state.df = load_data(path)
        logger.info("Loaded %d records from %s", len(app.state.df), path.name)
    except Exception:
        # Fail closed: the server starts, reports unhealthy and refuses queries.
        logger.exception("Could not load data file %s", path.name)
        app.state.df = None
    if not os.getenv("API_KEY"):
        logger.warning("API_KEY is not set: /query is open to anyone who can reach this server.")
    yield


# --- App ---------------------------------------------------------------------

_docs = _env_flag("DOCS_ENABLED", True)
app = FastAPI(
    title="Custom Data Query Server",
    description="Read-only structured queries over a CSV dataset.",
    version="1.0.0",
    lifespan=lifespan,
    docs_url="/docs" if _docs else None,
    redoc_url=None,
    openapi_url="/openapi.json" if _docs else None,
)

_origins = _allowed_origins()
if _origins:
    app.add_middleware(
        CORSMiddleware,
        allow_origins=_origins,
        allow_methods=["GET", "POST"],
        allow_headers=["Content-Type", "X-API-Key"],
        allow_credentials=False,
    )


@app.middleware("http")
async def limit_body_and_add_headers(request: Request, call_next):
    content_length = request.headers.get("content-length")
    if content_length is not None:
        try:
            too_big = int(content_length) > MAX_BODY_BYTES
        except ValueError:
            return JSONResponse({"error": "Invalid Content-Length header"}, status_code=400)
        if too_big:
            return JSONResponse({"error": "Request body too large"}, status_code=413)
    elif request.method == "POST":
        body = await request.body()
        if len(body) > MAX_BODY_BYTES:
            return JSONResponse({"error": "Request body too large"}, status_code=413)

    response = await call_next(request)
    response.headers.setdefault("X-Content-Type-Options", "nosniff")
    response.headers.setdefault("X-Frame-Options", "DENY")
    response.headers.setdefault("Referrer-Policy", "no-referrer")
    response.headers.setdefault("Cache-Control", "no-store")
    return response


@app.exception_handler(Exception)
async def unhandled_exception_handler(request: Request, exc: Exception) -> JSONResponse:
    # Log the details on the server; never send tracebacks or internals to clients.
    logger.exception("Unhandled error on %s %s", request.method, request.url.path)
    return JSONResponse({"error": "Internal server error"}, status_code=500)


# --- Auth --------------------------------------------------------------------

_api_key_header = APIKeyHeader(name="X-API-Key", auto_error=False)


def require_api_key(api_key: Annotated[str | None, Security(_api_key_header)]) -> None:
    """Require X-API-Key when the API_KEY environment variable is set."""
    expected = os.getenv("API_KEY", "")
    if not expected:
        return
    if not api_key or not hmac.compare_digest(api_key.encode(), expected.encode()):
        raise HTTPException(status_code=status.HTTP_401_UNAUTHORIZED, detail="Invalid API key")


# --- Request schema ----------------------------------------------------------

ShortText = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1, max_length=100)]
TextFilter = ShortText | Annotated[list[ShortText], Field(min_length=1, max_length=20)]
Hours = Annotated[float, Field(ge=-1_000_000, le=1_000_000, allow_inf_nan=False)]


def _drop_nulls(data: Any) -> Any:
    # LLMs often emit explicit nulls; treat them as "not given".
    if isinstance(data, dict):
        return {k: v for k, v in data.items() if v is not None}
    return data


class StrictModel(BaseModel):
    """Rejects unknown fields, so nothing outside the schema reaches the query."""

    model_config = ConfigDict(extra="forbid")

    @model_validator(mode="before")
    @classmethod
    def drop_nulls(cls, data: Any) -> Any:
        return _drop_nulls(data)


class Filters(StrictModel):
    name: TextFilter | None = None
    department: TextFilter | None = None
    role: TextFilter | None = None
    status: TextFilter | None = None


class NumberRange(StrictModel):
    gt: Hours | None = None
    gte: Hours | None = None
    lt: Hours | None = None
    lte: Hours | None = None


class DateRange(StrictModel):
    after: date | None = None
    before: date | None = None
    gte: date | None = None
    lte: date | None = None


class Ranges(StrictModel):
    project_hours: NumberRange | None = None
    join_date: DateRange | None = None


class Sort(StrictModel):
    field: SortField
    order: Literal["asc", "desc"] = "asc"


class QueryRequest(StrictModel):
    filters: Filters = Field(default_factory=Filters)
    ranges: Ranges = Field(default_factory=Ranges)
    # Case-insensitive text search across name, department, role and status.
    search: ShortText | None = None
    sort: Sort | None = None
    limit: int = Field(default=DEFAULT_LIMIT, ge=1, le=MAX_LIMIT)
    offset: int = Field(default=0, ge=0, le=MAX_OFFSET)


# --- Query logic -------------------------------------------------------------


def _as_list(value: str | list[str]) -> list[str]:
    return [value] if isinstance(value, str) else list(value)


def _apply_text_filters(result: pd.DataFrame, filters: Filters) -> pd.DataFrame:
    for column in TEXT_COLUMNS:
        value = getattr(filters, column)
        if value is None or column not in result.columns:
            continue
        wanted = {v.lower() for v in _as_list(value)}
        lowered = result[column].str.lower()
        if column == "role":
            # Partial match ("manager" finds "Marketing Manager"), literal text only.
            mask = pd.Series(False, index=result.index)
            for needle in wanted:
                mask |= lowered.str.contains(needle, regex=False, na=False).astype(bool)
        else:
            mask = lowered.isin(wanted).fillna(False).astype(bool)
        result = result[mask]
    return result


def _apply_ranges(result: pd.DataFrame, ranges: Ranges) -> pd.DataFrame:
    hours = ranges.project_hours
    if hours is not None and "project_hours" in result.columns:
        for op, value in (
            ("gt", hours.gt),
            ("gte", hours.gte),
            ("lt", hours.lt),
            ("lte", hours.lte),
        ):
            if value is None:
                continue
            col = result["project_hours"]
            mask = {"gt": col > value, "gte": col >= value, "lt": col < value, "lte": col <= value}[
                op
            ]
            result = result[mask]

    dates = ranges.join_date
    if dates is not None and "join_date" in result.columns:
        for op, value in (
            ("after", dates.after),
            ("gte", dates.gte),
            ("before", dates.before),
            ("lte", dates.lte),
        ):
            if value is None:
                continue
            col = result["join_date"]
            ts = pd.Timestamp(value)
            mask = {"after": col > ts, "gte": col >= ts, "before": col < ts, "lte": col <= ts}[op]
            result = result[mask]
    return result


def _apply_search(result: pd.DataFrame, search: str | None) -> pd.DataFrame:
    if not search:
        return result
    needle = search.lower()
    mask = pd.Series(False, index=result.index)
    for column in TEXT_COLUMNS:
        if column in result.columns:
            found = result[column].str.lower().str.contains(needle, regex=False, na=False)
            mask |= found.astype(bool)
    return result[mask]


def describe_data(df: pd.DataFrame) -> dict[str, Any]:
    """Columns and known values, so the CLI can ground the LLM in real data."""

    def distinct(column: str) -> list[str]:
        if column not in df.columns:
            return []
        values = df[column].dropna().astype(str).unique().tolist()
        return sorted(values)[:50]

    info: dict[str, Any] = {
        "columns": df.columns.tolist(),
        "records": len(df),
        "values": {col: distinct(col) for col in ("department", "status", "role")},
    }
    if "join_date" in df.columns and df["join_date"].notna().any():
        info["join_date_range"] = {
            "min": df["join_date"].min().strftime("%Y-%m-%d"),
            "max": df["join_date"].max().strftime("%Y-%m-%d"),
        }
    if "project_hours" in df.columns and df["project_hours"].notna().any():
        info["project_hours_range"] = {
            "min": float(df["project_hours"].min()),
            "max": float(df["project_hours"].max()),
        }
    return info


def run_query(df: pd.DataFrame, query: QueryRequest) -> tuple[list[dict[str, Any]], int]:
    """Apply the validated query and return (page of records, total matches).

    Only fixed, whitelisted operations run here. Values from the request are
    compared as plain data: no eval, no SQL, no regular expressions.
    """
    result = _apply_text_filters(df, query.filters)
    result = _apply_ranges(result, query.ranges)
    result = _apply_search(result, query.search)

    if query.sort is not None and query.sort.field in result.columns:
        result = result.sort_values(
            by=query.sort.field,
            ascending=query.sort.order == "asc",
            kind="stable",
            na_position="last",
        )

    total = len(result)
    page = result.iloc[query.offset : query.offset + query.limit].copy()
    for col in DATE_COLUMNS:
        if col in page.columns:
            page[col] = page[col].dt.strftime("%Y-%m-%d")
    # to_json turns NaN/NA into null, which keeps the response valid JSON.
    records = json.loads(page.to_json(orient="records"))
    return records, total


def get_dataframe(request: Request) -> pd.DataFrame:
    df = getattr(request.app.state, "df", None)
    if df is None:
        raise HTTPException(status_code=503, detail="Data is not available")
    return df


# --- Endpoints ---------------------------------------------------------------


@app.get("/", summary="Server status")
async def root() -> dict[str, str]:
    return {"message": "Custom Data Query Server is running."}


@app.get("/health", summary="Health check")
async def health(request: Request) -> JSONResponse:
    df = getattr(request.app.state, "df", None)
    if df is None:
        return JSONResponse({"status": "unhealthy"}, status_code=503)
    return JSONResponse({"status": "ok", "records": len(df)})


@app.post("/query", summary="Query the data", dependencies=[Depends(require_api_key)])
async def handle_query(
    query: QueryRequest, df: Annotated[pd.DataFrame, Depends(get_dataframe)]
) -> dict[str, Any]:
    records, total = run_query(df, query)
    logger.info("query matched %d records, returned %d", total, len(records))
    return {
        "data": records,
        "metadata": {
            "total_matches": total,
            "returned": len(records),
            "limit": query.limit,
            "offset": query.offset,
            "has_more": query.offset + len(records) < total,
        },
    }


@app.get("/schema", summary="Columns and known values", dependencies=[Depends(require_api_key)])
async def schema(df: Annotated[pd.DataFrame, Depends(get_dataframe)]) -> dict[str, Any]:
    return describe_data(df)
