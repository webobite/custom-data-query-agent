from fastapi.testclient import TestClient

from main import app


def test_root_is_up():
    with TestClient(app) as client:
        response = client.get("/")
    assert response.status_code == 200
