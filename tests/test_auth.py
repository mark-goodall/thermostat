import pytest

from thermostat_backend.auth import ApiKeys, Users, hash_password, verify_password
from thermostat_backend.pages import safe_redirect


def test_hash_is_salted_and_verifies():
    a, b = hash_password("correct horse"), hash_password("correct horse")
    assert a != b
    assert verify_password("correct horse", a)
    assert not verify_password("wrong horse", a)
    assert not verify_password("correct horse", "garbage")


def test_users_add_persists_and_verifies(tmp_path):
    path = tmp_path / "users.txt"
    path.write_text("# users\n")
    users = Users(path)
    users.add("alice", "password1")

    reloaded = Users(path)
    assert reloaded.names() == ["alice"]
    assert reloaded.verify("alice", "password1")
    assert not reloaded.verify("alice", "password2")
    assert not reloaded.verify("bob", "password1")
    assert path.read_text().startswith("# users\nalice:scrypt$")


@pytest.mark.parametrize(
    ("username", "password"),
    [
        ("alice", "password1"),
        ("", "password1"),
        ("a b", "password1"),
        ("a:b", "password1"),
        ("#a", "password1"),
        ("bob", "short"),
    ],
)
def test_users_add_rejects(tmp_path, username, password):
    path = tmp_path / "users.txt"
    path.touch()
    users = Users(path)
    users.add("alice", "password1")
    with pytest.raises(ValueError):
        users.add(username, password)
    assert Users(path).names() == ["alice"]


def test_api_keys_create_appends_after_unterminated_line(tmp_path):
    path = tmp_path / "keys.txt"
    path.write_text("old-key")  # no trailing newline
    keys = ApiKeys(path)
    new = keys.create(created_by="alice")

    assert keys.is_valid(new) and keys.is_valid("old-key")
    reloaded = ApiKeys(path)
    assert len(reloaded) == 2 and reloaded.is_valid(new)
    assert "# created by alice" in path.read_text()


@pytest.mark.parametrize(
    ("path", "expected"),
    [
        ("/users", "/users"),
        ("//evil.example", "/power-down"),
        ("https://evil.example", "/power-down"),
        ("/\\evil", "/power-down"),
    ],
)
def test_safe_redirect(path, expected):
    assert safe_redirect(path) == expected
