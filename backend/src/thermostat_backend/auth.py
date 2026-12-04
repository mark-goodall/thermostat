"""Credential files: API keys for the JSON API, and users with salted password hashes for the pages.

Both files are plain text, one entry per line; blank lines and lines starting with # are ignored.
Users file lines are `username:scrypt$<n>$<r>$<p>$<salt b64>$<hash b64>`.
"""

import argparse
import base64
import getpass
import hashlib
import hmac
import secrets
import sys
from datetime import UTC, datetime
from pathlib import Path

SCRYPT_N, SCRYPT_R, SCRYPT_P = 2**14, 8, 1
MIN_PASSWORD_LENGTH = 8


def hash_password(password: str) -> str:
    salt = secrets.token_bytes(16)
    digest = hashlib.scrypt(password.encode(), salt=salt, n=SCRYPT_N, r=SCRYPT_R, p=SCRYPT_P, dklen=32)
    return f"scrypt${SCRYPT_N}${SCRYPT_R}${SCRYPT_P}${_b64(salt)}${_b64(digest)}"


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode()


def verify_password(password: str, stored: str) -> bool:
    try:
        scheme, n, r, p, salt, digest = stored.split("$")
        if scheme != "scrypt":
            return False
        expected = base64.b64decode(digest)
        actual = hashlib.scrypt(
            password.encode(), salt=base64.b64decode(salt), n=int(n), r=int(r), p=int(p), dklen=len(expected)
        )
    except ValueError:
        return False
    return hmac.compare_digest(actual, expected)


# Checked against for unknown usernames so a login takes the same time whether or not the user exists.
_DUMMY_HASH = hash_password(secrets.token_hex(16))


def _entries(path: Path) -> list[str]:
    lines = (line.strip() for line in path.read_text().splitlines())
    return [line for line in lines if line and not line.startswith("#")]


def _append(path: Path, lines: list[str]) -> None:
    text = path.read_text() if path.exists() else ""
    prefix = "\n" if text and not text.endswith("\n") else ""
    with path.open("a") as f:
        f.write(prefix + "".join(line + "\n" for line in lines))


def validate_username(username: str) -> str | None:
    """Returns a reason the username is unusable, or None if it is fine."""
    if not username:
        return "Enter a username"
    if ":" in username or username.startswith("#") or any(c.isspace() for c in username):
        return "Usernames can't contain spaces or ':', or start with '#'"
    return None


class ApiKeys:
    def __init__(self, path: Path) -> None:
        self.path = path
        self._keys = _entries(path)

    def __len__(self) -> int:
        return len(self._keys)

    def is_valid(self, supplied: str) -> bool:
        # Compare against every key so timing does not reveal which one matched.
        valid = False
        for key in self._keys:
            valid |= secrets.compare_digest(supplied.encode(), key.encode())
        return valid

    def create(self, created_by: str) -> str:
        """Generate a key, append it to the file with a comment saying who made it, and return it."""
        key = secrets.token_urlsafe(32)
        _append(self.path, [f"# created by {created_by} {datetime.now(UTC):%Y-%m-%d %H:%M}Z", key])
        self._keys.append(key)
        return key


class Users:
    def __init__(self, path: Path) -> None:
        self.path = path
        self._hashes: dict[str, str] = {}
        for line in _entries(path):
            username, _, password_hash = line.partition(":")
            self._hashes[username] = password_hash

    def names(self) -> list[str]:
        return sorted(self._hashes)

    def verify(self, username: str, password: str) -> bool:
        stored = self._hashes.get(username)
        ok = verify_password(password, stored or _DUMMY_HASH)
        return ok and stored is not None

    def add(self, username: str, password: str) -> None:
        if reason := validate_username(username):
            raise ValueError(reason)
        if username in self._hashes:
            raise ValueError(f"User {username!r} already exists")
        if len(password) < MIN_PASSWORD_LENGTH:
            raise ValueError(f"Passwords need at least {MIN_PASSWORD_LENGTH} characters")
        password_hash = hash_password(password)
        _append(self.path, [f"{username}:{password_hash}"])
        self._hashes[username] = password_hash


def add_user_main() -> None:
    """Command-line tool to add a user, e.g. to create the first one."""
    parser = argparse.ArgumentParser(description="Add a user to a thermostat-backend users file")
    parser.add_argument("users_file", type=Path, help="users file (created if missing)")
    parser.add_argument("username")
    args = parser.parse_args()

    args.users_file.touch()
    users = Users(args.users_file)
    password = getpass.getpass("Password: ")
    if getpass.getpass("Repeat password: ") != password:
        sys.exit("Passwords don't match")
    try:
        users.add(args.username, password)
    except ValueError as e:
        sys.exit(str(e))
    print(f"Added {args.username} to {args.users_file}")
