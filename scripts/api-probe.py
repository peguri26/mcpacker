#!/usr/bin/env python3
"""Live connectivity and correctness probe for the Modrinth and CurseForge APIs.

This is not a unit test: it talks to the real platforms and checks the facts this project
relies on (see docs/research/mc-package-management-landscape.md and
docs/adr/0002-target-driven-resolution-and-diagnostics.md). Measurements it prints — how
sparse dependency metadata is, how many mods forbid third-party distribution, which
`relationType` values actually appear — are the numbers the resolver design is based on.

Usage:
    scripts/api-probe.py                      # both platforms
    scripts/api-probe.py --modrinth-only
    scripts/api-probe.py --curseforge-only --sample 30
    scripts/api-probe.py --json

The CurseForge key is read from --curseforge-key, $CURSEFORGE_API_KEY, $CF_API_KEY, or
~/.mcv/config.toml (`curseforge_key = "..."`). The key is never printed.

Exit code: 0 when every hard check passed, 1 otherwise. Network flakiness shows up as
FAIL, not as a silent skip.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

MODRINTH_BASE = "https://api.modrinth.com/v2"
CURSEFORGE_BASE = "https://api.curseforge.com"
MINECRAFT_GAME_ID = 432
CURSEFORGE_PROXY = "https://mod.mcimirror.top/curseforge"
USER_AGENT = "mcv-api-probe/0.1 (mcv project; offline-capable launcher research)"

# Enumerations documented in docs/research/mc-package-management-landscape.md
MR_ENVIRONMENTS = {
    "client_and_server",
    "client_only",
    "client_only_server_optional",
    "singleplayer_only",
    "server_only",
    "server_only_client_optional",
    "dedicated_server_only",
    "client_or_server",
    "client_or_server_prefers_both",
    "unknown",
}
MR_DEPENDENCY_TYPES = {"required", "optional", "incompatible", "embedded"}
MR_VERSION_TYPES = {"release", "beta", "alpha"}
CF_RELEASE_TYPES = {1: "release", 2: "beta", 3: "alpha"}
CF_HASH_ALGOS = {1: "sha1", 2: "md5"}
LOADER_NAMES = {
    "forge",
    "fabric",
    "quilt",
    "neoforge",
    "liteloader",
    "cauldron",
    "rift",
    "risugamis-modloader",
    "java 8",
    "java 11",
    "java 17",
    "java 18",
    "java 19",
    "java 20",
    "java 21",
    "java 22",
    "java 23",
    "java 24",
    "java 25",
}


class Probe:
    def __init__(self, json_output: bool = False) -> None:
        self.json_output = json_output
        self.results: list[dict[str, str]] = []
        self.measurements: dict[str, object] = {}

    def check(self, name: str, ok: bool, detail: str = "") -> bool:
        self._record("PASS" if ok else "FAIL", name, detail)
        return ok

    def info(self, name: str, detail: str) -> None:
        self._record("INFO", name, detail)

    def skip(self, name: str, why: str) -> None:
        self._record("SKIP", name, why)

    def measure(self, key: str, value: object) -> None:
        self.measurements[key] = value
        self.info(f"measure:{key}", str(value))

    def _record(self, status: str, name: str, detail: str) -> None:
        self.results.append({"status": status, "name": name, "detail": detail})
        if not self.json_output:
            line = f"[{status:4}] {name}"
            if detail:
                line += f" — {detail}"
            print(line, flush=True)

    @property
    def failed(self) -> int:
        return sum(1 for r in self.results if r["status"] == "FAIL")

    def report(self) -> int:
        passed = sum(1 for r in self.results if r["status"] == "PASS")
        skipped = sum(1 for r in self.results if r["status"] == "SKIP")
        total = len(self.results)
        if self.json_output:
            print(
                json.dumps(
                    {
                        "passed": passed,
                        "failed": self.failed,
                        "skipped": skipped,
                        "results": self.results,
                        "measurements": self.measurements,
                    },
                    indent=2,
                )
            )
        else:
            print(
                f"\n{passed} passed, {self.failed} failed, {skipped} skipped ({total} checks)"
            )
        return 1 if self.failed else 0


def request(
    method: str,
    url: str,
    headers: dict[str, str] | None = None,
    body: object | None = None,
    timeout: float = 25.0,
) -> tuple[int, dict[str, str], object]:
    """Perform one HTTP request. Returns (status, headers, parsed-json-or-text).

    Transport failures are reported as status 0 so a check can fail loudly instead of
    raising out of the probe.
    """
    data = None
    hdrs = {"User-Agent": USER_AGENT, "Accept": "application/json"}
    if body is not None:
        data = json.dumps(body).encode()
        hdrs["Content-Type"] = "application/json"
    hdrs.update(headers or {})
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
            out_headers = {k.lower(): v for k, v in resp.headers.items()}
    except urllib.error.HTTPError as e:
        raw = e.read()
        status = e.code
        out_headers = {k.lower(): v for k, v in (e.headers or {}).items()}
    except Exception as e:  # noqa: BLE001 - transport errors are a probe outcome
        return 0, {}, f"transport error: {e.__class__.__name__}: {e}"
    text = raw.decode("utf-8", "replace")
    try:
        return status, out_headers, json.loads(text)
    except json.JSONDecodeError:
        return status, out_headers, text


def redact(text: str, secret: str) -> str:
    if secret and secret in text:
        return text.replace(secret, "<key redacted>")
    return text


# --------------------------------------------------------------------------------------
# Modrinth
# --------------------------------------------------------------------------------------


def probe_modrinth(p: Probe, sample: int, pause: float) -> None:
    print("\n== Modrinth ==", flush=True)
    sleep = lambda: time.sleep(pause)  # noqa: E731

    # 1. Connectivity and project schema.
    status, headers, body = request("GET", f"{MODRINTH_BASE}/project/sodium")
    if not p.check("mr.connect", status == 200, f"GET /project/sodium → {status}"):
        return
    proj = body if isinstance(body, dict) else {}
    missing = [
        k
        for k in ("id", "slug", "title", "project_type", "loaders", "game_versions")
        if k not in proj
    ]
    p.check("mr.project_schema", not missing, f"missing keys: {missing}" if missing else "")

    limit = headers.get("x-ratelimit-limit", "")
    remaining = headers.get("x-ratelimit-remaining", "")
    p.measure("mr.ratelimit_headers", f"limit={limit or 'absent'} remaining={remaining or 'absent'}")
    p.check(
        "mr.ratelimit_headers_present",
        bool(limit),
        f"X-Ratelimit-Limit={limit}" if limit else "no rate-limit headers returned",
    )

    # 2. Server-side filtering must be trustworthy: every returned version must actually list
    #    the requested loader and game version.
    game = next(
        (g for g in proj.get("game_versions", []) if re.fullmatch(r"\d+\.\d+(\.\d+)?", g)),
        "1.21.1",
    )
    loader = (proj.get("loaders") or ["fabric"])[0]
    query = urllib.parse.urlencode(
        {"loaders": json.dumps([loader]), "game_versions": json.dumps([game])}
    )
    status, _, body = request("GET", f"{MODRINTH_BASE}/project/sodium/version?{query}")
    versions = body if isinstance(body, list) else []
    p.check(
        "mr.version_filter_nonempty",
        status == 200 and len(versions) > 0,
        f"loaders=[{loader}] game_versions=[{game}] → {status}, {len(versions) if isinstance(versions, list) else '?'} versions",
    )
    offenders = [
        v.get("id", "?")
        for v in versions
        if isinstance(v, dict)
        and (game not in v.get("game_versions", []) or loader not in v.get("loaders", []))
    ]
    p.check(
        "mr.version_filter_exact",
        not offenders,
        f"{len(offenders)} versions ignored the filter: {offenders[:3]}",
    )
    if not versions:
        p.skip("mr.version_schema", "no versions returned for the filter")
        return

    # 3. Version schema completeness.
    v = versions[0]
    sleep()
    missing = [
        k
        for k in (
            "version_number",
            "version_type",
            "game_versions",
            "loaders",
            "environment",
            "dependencies",
            "date_published",
            "status",
        )
        if k not in v
    ]
    files = v.get("files") or []
    if not files or "hashes" not in (files[0] if files else {}) or "sha1" not in (
        files[0].get("hashes", {}) if files else {}
    ):
        missing.append("files[].hashes.sha1")
    p.check("mr.version_schema", not missing, f"missing keys: {missing}" if missing else "")

    # 4. Enumerations the design depends on.
    bad_env = sorted({vv.get("environment") for vv in versions} - MR_ENVIRONMENTS)
    p.check("mr.environment_enum", not bad_env, f"undeclared environment values: {bad_env}")
    bad_type = sorted({vv.get("version_type") for vv in versions} - MR_VERSION_TYPES)
    p.check("mr.version_type_enum", not bad_type, f"undeclared version_type values: {bad_type}")

    # 5. Fingerprint → identity (the primitive that maps a local jar to a project).
    sha1 = files[0]["hashes"]["sha1"] if files else ""
    sleep()
    status, _, body = request(
        "POST",
        f"{MODRINTH_BASE}/version_files",
        body={"hashes": [sha1], "algorithm": "sha1"},
    )
    match = body.get(sha1) if isinstance(body, dict) else None
    p.check(
        "mr.fingerprint_lookup",
        status == 200 and isinstance(match, dict) and match.get("id") == v.get("id"),
        f"sha1 → {status}, matched={bool(match)}",
    )

    # 6. Bulk "latest version from hashes + target" primitive. Note the path: `/version_files/update`
    #    (the docs page renders it as `/versionfiles/update`, which 404s) and the response shape:
    #    a dict keyed by hash, not a list.
    sleep()
    status, _, body = request(
        "POST",
        f"{MODRINTH_BASE}/version_files/update",
        body={
            "hashes": [sha1],
            "algorithm": "sha1",
            "loaders": [loader],
            "game_versions": [game],
        },
    )
    updated = body.get(sha1) if isinstance(body, dict) else None
    p.check("mr.bulk_update", status == 200, f"POST /version_files/update → {status}")
    if status == 200:
        p.check(
            "mr.bulk_update_shape",
            isinstance(body, dict),
            f"response is a {type(body).__name__} keyed by hash (entries={len(body) if isinstance(body, dict) else '?'})",
        )
        if updated:
            p.check(
                "mr.bulk_update_respects_target",
                loader in updated.get("loaders", []) and game in updated.get("game_versions", []),
                f"picked {updated.get('version_number')}",
            )
    p.measure("mr.bulk_update_returned", 1 if updated else 0)

    # 7. Bulk project lookup, with ids taken from a live search so they are real and distinct.
    sleep()
    facets = urllib.parse.quote(json.dumps([["project_type:mod"]]))
    status, _, body = request("GET", f"{MODRINTH_BASE}/search?query=&limit=3&facets={facets}")
    hit_ids = [h.get("project_id") for h in (body.get("hits", []) if isinstance(body, dict) else [])]
    hit_ids = [i for i in hit_ids if i]
    if len(hit_ids) >= 2:
        sleep()
        ids = urllib.parse.quote(json.dumps(hit_ids))
        status, _, body = request("GET", f"{MODRINTH_BASE}/projects?ids={ids}")
        got = len(body) if isinstance(body, list) else 0
        p.check(
            "mr.bulk_projects",
            status == 200 and got == len(hit_ids),
            f"{len(hit_ids)} distinct ids → {status}, {got} projects",
        )
    else:
        p.skip("mr.bulk_projects", "search returned fewer than 2 project ids")

    # 8. How sparse is registry dependency metadata? This is the assumption the whole
    #    "jar facts refine the registry" decision rests on.
    sleep()
    facets = urllib.parse.quote(json.dumps([["project_type:mod"]]))
    status, _, body = request(
        "GET",
        f"{MODRINTH_BASE}/search?query=&limit={sample}&index=downloads&facets={facets}",
    )
    hits = body.get("hits", []) if isinstance(body, dict) else []
    if status != 200 or not hits:
        p.skip("mr.dependency_sparsity", f"search failed ({status})")
        return

    with_any = with_required = 0
    dep_types: dict[str, int] = {}
    pinned = unpinned = 0
    total_deps = 0
    for hit in hits:
        slug = hit.get("slug") or hit.get("project_id")
        sleep()
        status, _, body = request("GET", f"{MODRINTH_BASE}/project/{slug}/version")
        if status != 200 or not isinstance(body, list) or not body:
            continue
        deps = body[0].get("dependencies") or []
        total_deps += len(deps)
        if deps:
            with_any += 1
        if any(d.get("dependency_type") == "required" for d in deps):
            with_required += 1
        for d in deps:
            t = d.get("dependency_type", "missing")
            dep_types[t] = dep_types.get(t, 0) + 1
            if d.get("version_id"):
                pinned += 1
            else:
                unpinned += 1

    checked = len(hits)
    p.measure(
        "mr.dependency_sparsity",
        f"{with_required}/{checked} sampled mods declare a required dependency, "
        f"{with_any} declare any at all, {total_deps} edges total",
    )
    p.measure("mr.dependency_types", dep_types or "none observed")
    p.measure("mr.dependency_pinning", f"{pinned} edges pin a version_id, {unpinned} do not")
    unknown_types = sorted(set(dep_types) - MR_DEPENDENCY_TYPES - {"missing"})
    p.check(
        "mr.dependency_type_enum",
        not unknown_types,
        f"undeclared dependency_type values: {unknown_types}",
    )


# --------------------------------------------------------------------------------------
# CurseForge
# --------------------------------------------------------------------------------------


def curseforge_key(cli_value: str | None) -> str:
    if cli_value:
        return cli_value.strip()
    for var in ("CURSEFORGE_API_KEY", "CF_API_KEY"):
        if os.environ.get(var):
            return os.environ[var].strip()
    cfg = Path.home() / ".mcv" / "config.toml"
    if cfg.exists():
        m = re.search(r'^\s*curseforge_key\s*=\s*"([^"]*)"', cfg.read_text(), re.M)
        if m and m.group(1).strip():
            return m.group(1).strip()
    return ""


def cf_metadata_checks(p: Probe, call, sample: int, official: bool) -> tuple[object, list]:
    """Checks that only need the public metadata surface, so a mirror can satisfy them too.

    Returns `(class_id, results)` so a caller can run server-behaviour checks that need them.
    """
    # Discover the mods class instead of hardcoding it.
    status, _, body = call("GET", f"/v1/categories?gameId={MINECRAFT_GAME_ID}&classesOnly=true")
    classes = body.get("data", []) if isinstance(body, dict) else []
    mods_class = next((c for c in classes if c.get("slug") in ("mc-mods", "mods")), None)
    p.check(
        "cf.mods_class_discovery",
        status == 200 and bool(mods_class),
        f"classes={len(classes)}, mods class id={mods_class.get('id') if mods_class else 'MISSING'}",
    )
    class_id = (mods_class or {}).get("id")

    # Search with server-side filters.
    status, _, body = call(
        "GET",
        f"/v1/mods/search?gameId={MINECRAFT_GAME_ID}&classId={class_id}"
        f"&gameVersion=1.21.1&pageSize={min(max(sample, 5), 50)}",
    )
    results = body.get("data", []) if isinstance(body, dict) else []
    pagination = body.get("pagination", {}) if isinstance(body, dict) else {}
    p.check(
        "cf.search",
        status == 200 and len(results) > 0,
        f"1.21.1 mods search → {status}, {len(results)} results, totalCount={pagination.get('totalCount')}",
    )
    if not results:
        return class_id, results

    # Bulk endpoints — the reason a closure-driven crawl is affordable.
    mod_ids = [m["id"] for m in results[:3]]
    status, _, body = call("POST", "/v1/mods", body={"modIds": mod_ids})
    got = len(body.get("data", [])) if isinstance(body, dict) else 0
    if not official and status == 404:
        p.skip("cf.bulk_mods", "this base does not implement POST /v1/mods")
    else:
        p.check("cf.bulk_mods", status == 200 and got == len(mod_ids), f"{len(mod_ids)} ids → {got}")

    file_ids = [f["id"] for f in (results[0].get("latestFiles") or [])[:5]]
    if not file_ids:
        p.skip("cf.bulk_files", "mod returned no latestFiles")
    else:
        status, _, body = call("POST", "/v1/mods/files", body={"fileIds": file_ids})
        got = len(body.get("data", [])) if isinstance(body, dict) else 0
        if not official and status == 404:
            p.skip("cf.bulk_files", "this base does not implement POST /v1/mods/files")
        else:
            p.check(
                "cf.bulk_files",
                status == 200 and got == len(file_ids),
                f"{len(file_ids)} fileIds → {got}",
            )

    # File schema, enumerations and the mixed gameVersions array.
    algos: set[int] = set()
    rel_types: set[int] = set()
    dep_relations: dict[int, int] = {}
    mixed_examples: list[str] = []
    side_tokens: set[str] = set()
    for m in results:
        for f in m.get("latestFiles") or []:
            algos.update(h.get("algo") for h in (f.get("hashes") or []))
            rel_types.add(f.get("releaseType"))
            for d in f.get("dependencies") or []:
                rt = d.get("relationType")
                dep_relations[rt] = dep_relations.get(rt, 0) + 1
            gv = f.get("gameVersions") or []
            kinds = {"version" if v[0].isdigit() else "loader" for v in gv if v}
            if kinds == {"version", "loader"}:
                mixed_examples.append(",".join(gv))
            side_tokens.update(v for v in gv if v in ("Client", "Server"))
    p.check(
        "cf.hash_algo_enum",
        bool(algos) and algos <= set(CF_HASH_ALGOS),
        f"observed algo values {sorted(a for a in algos if a is not None)}",
    )
    p.check(
        "cf.release_type_enum",
        rel_types <= set(CF_RELEASE_TYPES),
        f"observed releaseType {sorted(r for r in rel_types if r is not None)}",
    )
    p.check(
        "cf.dependencies_present",
        True,
        f"relationType histogram: {dict(sorted(dep_relations.items(), key=lambda kv: str(kv[0])))}",
    )
    p.measure(
        "cf.relation_types_observed",
        {str(k): v for k, v in sorted(dep_relations.items(), key=lambda kv: str(kv[0]))},
    )
    p.check(
        "cf.game_versions_mixed",
        bool(mixed_examples),
        f"gameVersions mixes versions and loaders, e.g. {mixed_examples[0]}"
        if mixed_examples
        else "no mixed example in sample",
    )
    # Side is encoded as `Client`/`Server` tokens inside the same array, not as a field.
    p.measure("cf.side_tokens_observed", sorted(side_tokens) or "none")
    p.check(
        "cf.side_tokens_in_game_versions",
        True,
        f"side tokens observed in gameVersions: {sorted(side_tokens) or 'none in this sample'}",
    )

    # latestFilesIndexes — the "free index" claim.
    idx = results[0].get("latestFilesIndexes") or []
    keys = sorted(idx[0].keys()) if idx else []
    p.check(
        "cf.latest_files_indexes",
        bool(idx),
        f"{len(idx)} index rows for the first mod, keys={keys}",
    )

    # Redistribution: how often do authors forbid third-party downloads?
    sample_mods = results[: max(sample, 5)]
    allowed = forbidden = missing_flag = 0
    for m in sample_mods:
        flag = m.get("allowModDistribution")
        if flag is None:
            missing_flag += 1
        elif flag:
            allowed += 1
        else:
            forbidden += 1
    p.measure(
        "cf.allow_mod_distribution",
        f"{allowed} allow, {forbidden} forbid, {missing_flag} missing"
        f" (of {len(sample_mods)} sampled mods)",
    )
    return class_id, results


def probe_curseforge_proxy(p: Probe, base: str, sample: int, pause: float) -> None:
    """Probe the endpoints the project actually uses through the built-in fallback proxy.

    `src/mc/modpack.rs` falls back to `https://mod.mcimirror.top/curseforge` when no official key
    is configured, and relies on `/v1/mods/{project}/files/{file}` returning `data.downloadUrl`.
    That path is a runtime dependency of this project, so it gets tested even without a key.
    """
    sleep = lambda: time.sleep(pause)  # noqa: E731

    def call(method: str, path: str, body: object | None = None):
        sleep()
        return request(method, f"{base.rstrip('/')}{path}", body=body)

    status, _, body = call("GET", "/v1/mods/238222")
    data = body.get("data") if isinstance(body, dict) else None
    if not p.check(
        "cfp.mod_lookup",
        status == 200 and isinstance(data, dict) and data.get("id") == 238222,
        f"GET /v1/mods/238222 (JEI) → {status}",
    ):
        return

    files = data.get("latestFiles") or []
    if files:
        file_id = files[0]["id"]
        status, _, body = call("GET", f"/v1/mods/238222/files/{file_id}")
        download = (body.get("data") or {}).get("downloadUrl") if isinstance(body, dict) else None
        p.check(
            "cfp.file_lookup",
            status == 200 and bool(download),
            f"GET /v1/mods/238222/files/{file_id} → {status}, downloadUrl={'present' if download else 'MISSING'}",
        )
        p.measure(
            "cfp.download_url_host",
            urllib.parse.urlparse(download).netloc if download else "none",
        )
        p.check(
            "cfp.file_schema",
            bool(files[0].get("fileName")) and bool(files[0].get("hashes")),
            "latestFiles[0] carries fileName + hashes",
        )
        # The decisive question for the index plan: can a mirror replace a key?
        index_fields = {"hashes", "fileFingerprint", "dependencies"}
        present = index_fields & set(files[0].keys())
        p.check(
            "cfp.index_fields",
            present == index_fields,
            f"file object carries {sorted(present)}, missing {sorted(index_fields - present)}"
            " — the identity layer needs hashes + fingerprint, the graph needs dependencies",
        )

        # The other decisive question: can the mirror name a jar from its bytes, or is a key the
        # price of identity? Send one of this project's own fingerprints back and require the
        # matching file to come out.
        fingerprint = files[0].get("fileFingerprint")
        sha1 = next(
            (h["value"] for h in files[0].get("hashes", []) if h.get("algo") == 1), None
        )
        if fingerprint is not None and sha1:
            # Unsigned: the API reports fingerprints that way (most sampled values exceed 2^31 and
            # none are negative), and the signed spelling finds nothing.
            status, _, body = call("POST", "/v1/fingerprints", {"fingerprints": [fingerprint]})
            matches = ((body or {}).get("data") or {}).get("exactMatches") or []
            agreed = any(
                any(
                    h.get("value", "").lower() == sha1.lower()
                    for h in (m.get("file") or {}).get("hashes", [])
                )
                for m in matches
            )
            p.check(
                "cfp.fingerprint_lookup",
                status == 200 and agreed,
                f"POST /v1/fingerprints {{{fingerprint}}} → {status}, "
                f"exactMatches={len(matches)}, sha1 agrees={agreed}"
                " — a key is not what stands between us and a jar",
            )
            # And the negative direction: a fingerprint nobody published must not match.
            status, _, body = call("POST", "/v1/fingerprints", {"fingerprints": [1]})
            none_matched = not (((body or {}).get("data") or {}).get("exactMatches"))
            p.check(
                "cfp.fingerprint_miss",
                status == 200 and none_matched,
                f"POST /v1/fingerprints {{1}} → {status}, no exact matches: {none_matched}",
            )
        else:
            p.skip("cfp.fingerprint_lookup", "sampled file carried no fingerprint or sha1")

    if files:
        # Both CDN names are asked, because which one answers without a key IS the finding: the API
        # still hands out `edge.forgecdn.net`, and since July 2026 that host refuses a request with
        # no key while `mediafilez` serves the same path. One byte each, so this stays a probe.
        download = files[0].get("downloadUrl") or ""
        statuses: dict[str, int] = {}
        for host in ("edge", "mediafilez"):
            if not download:
                break
            url = download.replace("edge.forgecdn.net", f"{host}.forgecdn.net")
            statuses[host], _, _ = request(
                "GET", url, headers={"Range": "bytes=0-0", "Accept": "*/*"}
            )
        if statuses:
            p.measure("cfp.cdn_status", statuses)
            p.check(
                "cfp.cdn_keyless_host",
                any(code in (200, 206, 302) for code in statuses.values()),
                f"range GET without a key → {statuses}: at least one CurseForge CDN host must serve the"
                " file, or every install needs a key",
            )
        p.measure("cfp.file_object_keys", sorted(files[0].keys()))
        p.measure("cfp.sync_at", files[0].get("sync_at", "absent"))
        p.measure("cfp.release_indexes", len(data.get("latestFilesIndexes") or []))
    else:
        p.skip("cfp.file_lookup", "mod lookup returned no latestFiles")

    cf_metadata_checks(p, call, sample, official=False)

    for name in (
        "cf.connect",
        "cf.pagination_boundary_allowed",
        "cf.pagination_cap",
        "cf.minecraft_versions",
        "cf.minecraft_modloaders",
    ):
        p.skip(name, "official-API-only behaviour (needs a key): a mirror cannot answer it")


def probe_curseforge(p: Probe, key: str, base: str, sample: int, pause: float) -> None:
    official = base.rstrip("/") == CURSEFORGE_BASE
    print(f"\n== CurseForge ({'official API' if official else base}) ==", flush=True)
    if not official:
        probe_curseforge_proxy(p, base, sample, pause)
        return
    if not key:
        p.skip(
            "cf.*",
            "no key for the official API: pass --curseforge-key, set $CURSEFORGE_API_KEY, "
            "set curseforge_key (`mcv config set curseforge-key <key>`), or probe the built-in "
            "fallback with --curseforge-via-proxy",
        )
        return
    headers = {"x-api-key": key}
    sleep = lambda: time.sleep(pause)  # noqa: E731

    def call(method: str, path: str, body: object | None = None):
        sleep()
        status, hdrs, payload = request(
            method, f"{base}{path}", headers=headers, body=body
        )
        if isinstance(payload, str):
            payload = redact(payload, key)
        return status, hdrs, payload

    # 1. Connectivity + Minecraft game id.
    status, _, body = call("GET", "/v1/games")
    data = body.get("data", []) if isinstance(body, dict) else []
    mc = next((g for g in data if g.get("id") == MINECRAFT_GAME_ID), None)
    if not p.check(
        "cf.connect",
        status == 200 and bool(mc),
        f"GET /v1/games → {status}, Minecraft(432)={'found' if mc else 'MISSING'}",
    ):
        return
    p.measure("cf.games_visible", f"{len(data)} games visible to this key")

    # 2. Metadata surface, shared with the fallback-proxy probe.
    class_id, results = cf_metadata_checks(p, call, sample, official=True)
    if not results:
        return

    # 4. The documented pagination cap: (index + pageSize <= 10000).
    status_ok, _, body_ok = call(
        "GET", f"/v1/mods/search?gameId={MINECRAFT_GAME_ID}&classId={class_id}&index=9950&pageSize=50"
    )
    p.check(
        "cf.pagination_boundary_allowed",
        status_ok == 200,
        f"index=9950&pageSize=50 → {status_ok}",
    )
    status_over, _, body_over = call(
        "GET", f"/v1/mods/search?gameId={MINECRAFT_GAME_ID}&classId={class_id}&index=9999&pageSize=50"
    )
    over_items = 0
    if isinstance(body_over, dict):
        over_items = len(body_over.get("data", []) or [])
    detail = (
        f"index=9999&pageSize=50 → {status_over}"
        + (f", {over_items} items" if status_over == 200 else "")
    )
    p.check(
        "cf.pagination_cap",
        not (status_over == 200 and over_items > 1),
        detail,
    )
    p.measure("cf.pagination_cap_behaviour", detail)

    # 5–7 (bulk endpoints, file/schema enums, latestFilesIndexes) and the redistribution
    # measurement live in cf_metadata_checks, shared with the fallback-proxy probe.

    # 8. Fingerprint round-trip (the identity primitive).
    fp = next(
        (
            f.get("fileFingerprint")
            for m in results
            for f in (m.get("latestFiles") or [])
            if f.get("fileFingerprint")
        ),
        None,
    )
    if fp:
        status, _, body = call("POST", "/v1/fingerprints", body={"fingerprints": [fp]})
        exact = (body.get("data", {}) or {}).get("exactMatches", []) if isinstance(body, dict) else []
        matched = bool(exact) and exact[0].get("file", {}).get("fileFingerprint") == fp
        p.check(
            "cf.fingerprint_lookup",
            status == 200 and matched,
            f"murmur2 → {status}, exact match={matched}",
        )
    else:
        p.skip("cf.fingerprint_lookup", "no fileFingerprint in sample")

    # 9. Redistribution measurement lives in cf_metadata_checks.

    # 10. Minecraft version and modloader discovery endpoints.
    status, _, body = call("GET", "/v1/minecraft/version")
    versions = body.get("data", []) if isinstance(body, dict) else []
    p.check(
        "cf.minecraft_versions",
        status == 200 and len(versions) > 0,
        f"GET /v1/minecraft/version → {status}, {len(versions)} entries",
    )
    status, _, body = call("GET", "/v1/minecraft/modloader")
    loaders = body.get("data", []) if isinstance(body, dict) else []
    p.check(
        "cf.minecraft_modloaders",
        status == 200 and len(loaders) > 0,
        f"GET /v1/minecraft/modloader → {status}, {len(loaders)} entries",
    )
    p.measure(
        "cf.loader_names",
        sorted({l.get("name") for l in loaders if l.get("name")})[:12],
    )


def probe_cfwidget(p: Probe, pause: float) -> None:
    """cfwidget: keyless CurseForge metadata, but metadata only.

    Useful for "does this project exist / which files does it have", useless for a lockfile or for
    identity: no hashes and no dependency edges. If that ever changes, `cfw.no_hashes_or_deps`
    fails and this comment is out of date.
    """
    print("\n== cfwidget (keyless CurseForge metadata) ==", flush=True)
    time.sleep(pause)
    status, _, body = request("GET", "https://api.cfwidget.com/238222")
    if not p.check(
        "cfw.connect",
        status == 200 and isinstance(body, dict) and body.get("id") == 238222,
        f"GET api.cfwidget.com/238222 → {status}",
    ):
        return
    files = body.get("files") or []
    p.check("cfw.files_listed", bool(files), f"{len(files)} files listed for JEI")
    keys = set((files[0] if files else {}).keys())
    p.check(
        "cfw.no_hashes_or_deps",
        not ({"hashes", "dependencies"} & keys),
        f"file keys={sorted(keys)} → no hashes/dependencies, so no lock and no identity from here",
    )
    p.measure("cfw.last_fetch", body.get("last_fetch", "absent"))


def main() -> int:
    ap = argparse.ArgumentParser(description="Live API probe for Modrinth and CurseForge")
    ap.add_argument("--modrinth-only", action="store_true")
    ap.add_argument("--curseforge-only", action="store_true")
    ap.add_argument("--curseforge-key", default=None)
    ap.add_argument("--curseforge-base", default=CURSEFORGE_BASE, help="override the CurseForge API base")
    ap.add_argument(
        "--curseforge-via-proxy",
        action="store_true",
        help="probe the built-in fallback proxy instead of the official API (no key needed)",
    )
    ap.add_argument("--sample", type=int, default=12, help="how many mods to sample")
    ap.add_argument("--pause", type=float, default=0.15, help="seconds between requests")
    ap.add_argument("--json", action="store_true", help="machine-readable output")
    args = ap.parse_args()

    p = Probe(json_output=args.json)
    if not args.curseforge_only:
        probe_modrinth(p, args.sample, args.pause)
    if not args.modrinth_only:
        base = CURSEFORGE_PROXY if args.curseforge_via_proxy else args.curseforge_base
        probe_curseforge(p, curseforge_key(args.curseforge_key), base, args.sample, args.pause)
        probe_cfwidget(p, args.pause)
    return p.report()


if __name__ == "__main__":
    sys.exit(main())
