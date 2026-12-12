#!/usr/bin/python3
"""Lightweight 4-hour update checker for Omarchy Task Manager.

stdlib-only (runs under `/usr/bin/python3 -I -S`), zero external commands for
HTTP (uses urllib + system TLS CA bundle), ETag/304 conditional requests,
strict semver validation, and at-most-once desktop notifications per version.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import ssl
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

PLUGIN_ID = "io.github.avillagran.omarchy-task-manager"
MANIFEST_URL = "https://raw.githubusercontent.com/avillagran/omarchy-task-manager/main/manifest.json"
CHECK_INTERVAL_SEC = 4 * 3600       # 4 hours between network checks
ERROR_BACKOFF_SEC = 15 * 60         # retry after 15 min on transient network failure
HTTP_TIMEOUT_SEC = 5
MAX_RESPONSE_BYTES = 8192
SEMVER_RE = re.compile(r"^v?(\d{1,3})\.(\d{1,3})\.(\d{1,3})$")


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuse redirects so requests never leave raw.githubusercontent.com."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(
            req.full_url, code, "redirect refused", headers, fp
        )


def parse_semver(raw):
    if not isinstance(raw, str):
        return None
    m = SEMVER_RE.match(raw.strip())
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def format_semver(tup):
    return "%d.%d.%d" % tup


def read_local_manifest(plugin_dir):
    path = Path(plugin_dir) / "manifest.json"
    try:
        raw = path.read_bytes()[:MAX_RESPONSE_BYTES]
        data = json.loads(raw.decode("utf-8"))
    except (OSError, UnicodeDecodeError, ValueError):
        return (PLUGIN_ID, None)
    pid = data.get("id")
    if not isinstance(pid, str) or not re.match(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$", pid):
        pid = PLUGIN_ID
    return (pid, parse_semver(data.get("version")))


def _safe_cache_dir(plugin_dir):
    """Return a private 0700 cache dir outside the watched plugin directory."""
    source = Path(plugin_dir).resolve()
    configured = os.environ.get("XDG_CACHE_HOME", "")
    base = Path(configured) if configured.startswith("/") else Path.home() / ".cache"
    base = base.resolve()
    watched = (Path.home() / ".config/omarchy/plugins").resolve()
    if base.is_relative_to(source) or base.is_relative_to(watched):
        base = (Path.home() / ".cache").resolve()
    if base.is_relative_to(source) or base.is_relative_to(watched):
        raise OSError("cache directory must be outside the plugin source tree")
    base.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(base, os.O_RDONLY | os.O_DIRECTORY)
    try:
        name = "omarchy-task-manager"
        try:
            os.mkdir(name, mode=0o700, dir_fd=fd)
        except FileExistsError:
            pass
        child = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
        try:
            info = os.fstat(child)
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
                raise OSError("unsafe cache directory ownership")
            os.fchmod(child, 0o700)
        finally:
            os.close(child)
    finally:
        os.close(fd)
    return base / "omarchy-task-manager"


def _read_cache(cache_file):
    try:
        fd = os.open(cache_file, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        return {}
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_size > 16384:
            return {}
        with os.fdopen(fd, "rb") as f:
            data = json.loads(f.read(16384).decode("utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, UnicodeDecodeError, ValueError):
        return {}


def _write_cache_atomic(cache_dir, cache_file, data):
    payload = json.dumps(data, separators=(",", ":")).encode("utf-8")
    fd, tmp_name = tempfile.mkstemp(prefix=".update-check-", dir=str(cache_dir))
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as f:
            f.write(payload)
        os.replace(tmp_name, cache_file)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def fetch_remote_version(current_ver, etag=None):
    """Fetch remote manifest.json with strict TLS, ETag, and byte cap.

    Returns (status, version_tuple_or_None, new_etag_or_None, err_str).
    status is one of: "ok", "not_modified", "error".
    """
    headers = {
        "User-Agent": "omarchy-task-manager/%s" % (current_ver or "0.0.0"),
        "Accept": "application/json",
    }
    if isinstance(etag, str) and 1 <= len(etag) <= 128 and "\r" not in etag and "\n" not in etag:
        headers["If-None-Match"] = etag

    req = urllib.request.Request(MANIFEST_URL, headers=headers, method="GET")
    ctx = ssl.create_default_context()
    opener = urllib.request.build_opener(
        urllib.request.HTTPSHandler(context=ctx),
        _NoRedirect(),
    )
    try:
        with opener.open(req, timeout=HTTP_TIMEOUT_SEC) as resp:
            raw = resp.read(MAX_RESPONSE_BYTES + 1)
            if len(raw) > MAX_RESPONSE_BYTES:
                return ("error", None, etag, "response too large")
            new_etag = resp.headers.get("ETag")
            data = json.loads(raw.decode("utf-8"))
            ver = parse_semver(data.get("version")) if isinstance(data, dict) else None
            if ver is None:
                return ("error", None, etag, "invalid remote version")
            return ("ok", ver, new_etag, "")
    except urllib.error.HTTPError as e:
        if e.code == 304:
            return ("not_modified", None, etag, "")
        return ("error", None, etag, "http %d" % e.code)
    except (urllib.error.URLError, OSError, ValueError, UnicodeDecodeError) as e:
        return ("error", None, etag, str(e)[:120])


def can_omarchy_plugin_update(plugin_id):
    """Matches /usr/share/omarchy/bin/omarchy-plugin-update git-checkout check."""
    git_dir = Path.home() / ".config/omarchy/plugins" / plugin_id / ".git"
    return git_dir.exists()


def send_desktop_notification(title, body):
    notify = shutil.which("notify-send")
    if not notify:
        return False
    try:
        subprocess.run(
            [
                notify,
                "-a", "Task Manager",
                "-u", "normal",
                "-i", "system-software-update",
                "--",
                title[:160],
                body[:320],
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=3,
            check=False,
        )
        return True
    except (OSError, subprocess.SubprocessError):
        return False


def check_updates(plugin_dir, force=False, notify_title="", notify_body="", now=None):
    now_ts = int(time.time() if now is None else now)
    plugin_id, local_tup = read_local_manifest(plugin_dir)
    current_str = format_semver(local_tup) if local_tup else ""
    can_update = can_omarchy_plugin_update(plugin_id)

    result = {
        "current": current_str,
        "latest": current_str,
        "update_available": False,
        "can_update": can_update,
        "notified": False,
        "checked_at": 0,
        "cached": False,
        "error": "",
    }
    if local_tup is None:
        result["error"] = "invalid local manifest"
        return result

    try:
        cache_dir = _safe_cache_dir(plugin_dir)
    except OSError as e:
        result["error"] = str(e)[:120]
        return result

    cache_file = cache_dir / "update-check.json"
    cache = _read_cache(cache_file)
    last_checked = cache.get("checked_at")
    if not isinstance(last_checked, int) or last_checked > now_ts + 300:
        last_checked = 0
    cached_latest = parse_semver(cache.get("latest_version"))
    cached_etag = cache.get("etag") if isinstance(cache.get("etag"), str) else None
    notified_ver = cache.get("notified_version") if isinstance(cache.get("notified_version"), str) else ""

    use_cache = (not force) and last_checked > 0 and (now_ts - last_checked) < CHECK_INTERVAL_SEC
    latest_tup = cached_latest
    dirty = False

    if use_cache:
        result["cached"] = True
        result["checked_at"] = last_checked
    else:
        status, fetched_tup, new_etag, err = fetch_remote_version(current_str, etag=cached_etag)
        if status == "ok" and fetched_tup is not None:
            latest_tup = fetched_tup
            cache["latest_version"] = format_semver(fetched_tup)
            cache["checked_at"] = now_ts
            if isinstance(new_etag, str) and len(new_etag) <= 128:
                cache["etag"] = new_etag
            result["checked_at"] = now_ts
            dirty = True
        elif status == "not_modified":
            cache["checked_at"] = now_ts
            result["checked_at"] = now_ts
            dirty = True
        else:
            # Transient error: keep last known latest_version, back off 15 min
            backoff_ts = max(1, now_ts - (CHECK_INTERVAL_SEC - ERROR_BACKOFF_SEC))
            cache["checked_at"] = backoff_ts
            result["checked_at"] = last_checked or backoff_ts
            result["error"] = err
            dirty = True

    if latest_tup is not None:
        latest_str = format_semver(latest_tup)
        result["latest"] = latest_str
        if latest_tup > local_tup:
            result["update_available"] = True
            if notify_title and notify_body and notified_ver != latest_str:
                t = (
                    notify_title
                    .replace("{latest}", latest_str)
                    .replace("{current}", current_str)
                    .replace("%1", latest_str)
                    .replace("%2", current_str)
                )
                b = (
                    notify_body
                    .replace("{latest}", latest_str)
                    .replace("{current}", current_str)
                    .replace("%1", latest_str)
                    .replace("%2", current_str)
                )
                if send_desktop_notification(t, b):
                    cache["notified_version"] = latest_str
                    result["notified"] = True
                    dirty = True

    if dirty:
        try:
            _write_cache_atomic(cache_dir, cache_file, cache)
        except OSError:
            pass

    return result


def main(argv=None):
    ap = argparse.ArgumentParser(description="Check for Task Manager updates.")
    ap.add_argument("--force", action="store_true", help="Ignore 4-hour cache")
    ap.add_argument("--notify-title", default="", help="Localized notification title")
    ap.add_argument("--notify-body", default="", help="Localized notification body")
    args = ap.parse_args(argv)

    plugin_dir = Path(__file__).resolve().parent.parent
    res = check_updates(
        plugin_dir,
        force=args.force,
        notify_title=args.notify_title,
        notify_body=args.notify_body,
    )
    sys.stdout.write(json.dumps(res, separators=(",", ":")) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
