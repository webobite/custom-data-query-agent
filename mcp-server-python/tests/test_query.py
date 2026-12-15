import pytest
from fastapi.testclient import TestClient

import main


@pytest.fixture
def client(monkeypatch):
    monkeypatch.delenv("API_KEY", raising=False)
    with TestClient(main.app) as c:
        yield c


@pytest.fixture
def secured_client(monkeypatch):
    monkeypatch.setenv("API_KEY", "test-key")
    with TestClient(main.app) as c:
        yield c


def query(client, body, **headers):
    return client.post("/query", json=body, headers=headers)


def test_health_reports_record_count(client):
    response = client.get("/health")
    assert response.status_code == 200
    assert response.json()["status"] == "ok"
    assert response.json()["records"] > 0


def test_filter_by_department_is_case_insensitive(client):
    response = query(client, {"filters": {"department": "engineering"}})
    assert response.status_code == 200
    data = response.json()["data"]
    assert data
    assert all(row["department"] == "Engineering" for row in data)


def test_ranges_sort_and_limit(client):
    body = {
        "ranges": {"project_hours": {"gt": 50}},
        "sort": {"field": "project_hours", "order": "desc"},
        "limit": 3,
    }
    data = query(client, body).json()["data"]
    hours = [row["project_hours"] for row in data]
    assert len(data) <= 3
    assert all(h > 50 for h in hours)
    assert hours == sorted(hours, reverse=True)


def test_less_than_range(client):
    data = query(client, {"ranges": {"project_hours": {"lt": 60}}, "limit": 100}).json()["data"]
    assert data
    assert all(row["project_hours"] < 60 for row in data)


def test_date_range(client):
    body = {"ranges": {"join_date": {"after": "2023-01-01"}}, "limit": 100}
    data = query(client, body).json()["data"]
    assert data
    assert all(row["join_date"] > "2023-01-01" for row in data)


def test_metadata_counts_all_matches(client):
    body = {"limit": 2}
    meta = query(client, body).json()["metadata"]
    assert meta["returned"] == 2
    assert meta["total_matches"] >= 2


def test_unknown_filter_field_is_rejected(client):
    response = query(client, {"filters": {"__class__": "x"}})
    assert response.status_code == 422


def test_unknown_top_level_field_is_rejected(client):
    response = query(client, {"query": "DROP TABLE employees"})
    assert response.status_code == 422


def test_sort_field_must_be_whitelisted(client):
    response = query(client, {"sort": {"field": "password"}})
    assert response.status_code == 422


@pytest.mark.parametrize("limit", [0, -1, 101, 10_000_000])
def test_limit_is_bounded(client, limit):
    assert query(client, {"limit": limit}).status_code == 422


def test_role_filter_is_not_a_regular_expression(client):
    # A catastrophic-backtracking pattern must be treated as plain text.
    response = query(client, {"filters": {"role": "(a+)+$"}})
    assert response.status_code == 200
    assert response.json()["data"] == []


def test_role_filter_partial_match(client):
    data = query(client, {"filters": {"role": "manager"}, "limit": 100}).json()["data"]
    assert data
    assert all("manager" in row["role"].lower() for row in data)


def test_oversized_body_is_rejected(client):
    body = {"filters": {"name": ["x" * 90] * 20}, "search": "y" * 100}
    big = '{"pad":"' + "z" * 20_000 + '"}'
    assert query(client, body).status_code in (200, 422)
    response = client.post("/query", content=big, headers={"Content-Type": "application/json"})
    assert response.status_code == 413


def test_errors_do_not_leak_internals(client, monkeypatch):
    def boom(*_args, **_kwargs):
        raise RuntimeError("secret internal detail")

    monkeypatch.setattr(main, "run_query", boom)
    with TestClient(main.app, raise_server_exceptions=False) as c:
        response = c.post("/query", json={})
    assert response.status_code == 500
    assert "secret" not in response.text
    assert "Traceback" not in response.text


def test_api_key_required_when_configured(secured_client):
    assert query(secured_client, {}).status_code == 401
    assert query(secured_client, {}, **{"X-API-Key": "wrong"}).status_code == 401
    assert query(secured_client, {}, **{"X-API-Key": "test-key"}).status_code == 200


def test_health_does_not_need_api_key(secured_client):
    assert secured_client.get("/health").status_code == 200


def test_security_headers(client):
    response = client.get("/")
    assert response.headers["X-Content-Type-Options"] == "nosniff"
    assert response.headers["X-Frame-Options"] == "DENY"


def test_missing_data_file_fails_closed(monkeypatch, tmp_path):
    monkeypatch.setenv("DATA_FILE_PATH", str(tmp_path / "missing.csv"))
    monkeypatch.delenv("API_KEY", raising=False)
    with TestClient(main.app) as c:
        assert c.get("/health").status_code == 503
        assert c.post("/query", json={}).status_code == 503


def test_search_matches_any_text_column(client):
    data = query(client, {"search": "develop", "limit": 100}).json()["data"]
    assert data
    assert all("develop" in row["role"].lower() for row in data)


def test_search_is_literal(client):
    response = query(client, {"search": ".*"})
    assert response.status_code == 200
    assert response.json()["data"] == []


def test_has_more_and_offset(client):
    first = query(client, {"limit": 5, "sort": {"field": "id"}}).json()
    assert first["metadata"]["has_more"] is True
    second = query(client, {"limit": 5, "offset": 5, "sort": {"field": "id"}}).json()
    first_ids = {row["id"] for row in first["data"]}
    assert not first_ids & {row["id"] for row in second["data"]}


def test_schema_lists_known_values(client):
    response = client.get("/schema")
    assert response.status_code == 200
    body = response.json()
    assert "Engineering" in body["values"]["department"]
    assert body["join_date_range"]["min"] <= body["join_date_range"]["max"]


def test_schema_needs_api_key(secured_client):
    assert secured_client.get("/schema").status_code == 401
    assert secured_client.get("/schema", headers={"X-API-Key": "test-key"}).status_code == 200
