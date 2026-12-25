use std::sync::LazyLock;

/// Cross-platform, 100% manifest-driven host probe script.
///
/// Consumes a JSON request payload on `sys.argv[1]` containing:
/// - `host_name`: host key from `fleet.json`
/// - `host_harnesses`: list of harnesses enabled on this host
/// - `all_harnesses`: union of harnesses across all hosts
/// - `versions`: `versions` section from `fleet.json` (`ades`, `harnesses`, `tools`, `toolchains`, `toolsByOs`, `versionArgs`)
/// - `harness`: `harness` section from `fleet.json`
/// - `tools`: `tools` section from `fleet.json`
/// - `expected`: list of expected project checkouts `{name, dest, repo}`
/// - `paseo_enabled`: bool
pub const PROBE_SCRIPT: &str = r##"
import hashlib, json, os, re, shutil, subprocess, sys
from pathlib import Path

HOME = Path.home()
AGENTS = HOME / ".agents"

_PROBE_REQ = json.loads(sys.argv[1]) if len(sys.argv) > 1 else {}

HOST_OS = "darwin" if sys.platform == "darwin" else ("linux" if sys.platform.startswith("linux") else sys.platform)

EXTRA_PATHS = [
    str(HOME / ".local" / "bin"),
    str(HOME / ".opencode" / "bin"),
    str(HOME / ".cargo" / "bin"),
    str(HOME / "opt" / "node" / "bin"),
    "/opt/homebrew/bin",
    "/usr/local/go/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    str(HOME / ".bun" / "bin"),
    str(HOME / ".npm-global" / "bin"),
    str(HOME / ".volta" / "bin"),
]
nvm_versions = HOME / ".nvm" / "versions" / "node"
if nvm_versions.is_dir():
    for v in sorted(nvm_versions.iterdir(), reverse=True):
        b = v / "bin"
        if b.is_dir():
            EXTRA_PATHS.append(str(b))
            break

ENV = os.environ.copy()
ENV["PATH"] = ":".join(EXTRA_PATHS + [ENV.get("PATH", "")])

def _load_local_fleet():
    fj = AGENTS / "fleet.json"
    if not fj.exists():
        return {}
    try:
        return json.loads(fj.read_text())
    except Exception:
        return {}

_LOCAL_FLEET = _load_local_fleet()
HOST_NAME = _PROBE_REQ.get("host_name") or ""
HOST_HARNESSES = _PROBE_REQ.get("host_harnesses")
if HOST_HARNESSES is None:
    HOST_HARNESSES = (_LOCAL_FLEET.get("hosts") or {}).get(HOST_NAME, {}).get("harnesses") or []
VERSIONS_CFG = _PROBE_REQ.get("versions") if "versions" in _PROBE_REQ else (_LOCAL_FLEET.get("versions") or {})
HARNESS_CFG = _PROBE_REQ.get("harness") if "harness" in _PROBE_REQ else (_LOCAL_FLEET.get("harness") or {})
TOOLS_CFG = _PROBE_REQ.get("tools") if "tools" in _PROBE_REQ else (_LOCAL_FLEET.get("tools") or {})

VERSION_ARG_EXCEPTIONS = {
    "go": ["version"],
    "rex": ["--version"],
    "tmux": ["-V"],
    "ssh": ["-V"],
}

def version_args_for(tool):
    overrides = (VERSIONS_CFG or {}).get("versionArgs") or {}
    if isinstance(overrides, dict):
        ov = overrides.get(tool)
        if isinstance(ov, list) and ov:
            return [str(x) for x in ov]
    return VERSION_ARG_EXCEPTIONS.get(tool, ["--version"])

def collect_probe_targets():
    names = set()
    vcfg = VERSIONS_CFG or {}
    for section in ("ades", "harnesses", "tools", "toolchains"):
        m = vcfg.get(section)
        if isinstance(m, dict):
            names.update(k for k in m.keys() if k)
    tools_by_os = vcfg.get("toolsByOs")
    if isinstance(tools_by_os, dict):
        for os_key, os_map in tools_by_os.items():
            norm = "darwin" if os_key.lower() == "macos" else os_key.lower()
            if norm == HOST_OS and isinstance(os_map, dict):
                names.update(k for k in os_map.keys() if k)
    for h in (_PROBE_REQ.get("all_harnesses") or HOST_HARNESSES or []):
        if h:
            names.add(h)
    return [(name, version_args_for(name)) for name in sorted(names)]

def matches_host_scope(scope, host_name):
    if scope is None:
        return False
    if isinstance(scope, str):
        return scope == "all" or scope == host_name
    if isinstance(scope, list):
        return host_name in scope
    return False

def matches_mcp_host_scope(scope, host_name):
    if not host_name or scope is None:
        return True
    return matches_host_scope(scope, host_name)

def run(cmd, timeout=4, cwd=None):
    try:
        p = subprocess.run(cmd, env=ENV, capture_output=True, text=True, timeout=timeout, cwd=cwd)
        return p.returncode, (p.stdout or "").strip(), (p.stderr or "").strip()
    except Exception as e:
        return 1, "", str(e)

def first_version(bin_name, args=("--version",)):
    exe = shutil.which(bin_name, path=ENV["PATH"])
    if not exe:
        return None
    rc, out, err = run([exe, *args], timeout=4)
    text = out or err
    if not text:
        return "installed"
    line = text.splitlines()[0].strip()
    m = re.search(r"\d+\.\d+\.\d+(?:-[\w.-]+)?", line)
    return m.group(0) if m else line[:20]

def agents_rev():
    if (AGENTS / ".git").exists():
        rc, sha, _ = run(["git", "-C", str(AGENTS), "rev-parse", "--short", "HEAD"])
        _, st, _ = run(["git", "-C", str(AGENTS), "status", "--porcelain"])
        if rc == 0 and sha:
            return sha + ("*" if st else "")
    rev_file = AGENTS / ".fleet-rev"
    if rev_file.exists():
        try:
            d = json.loads(rev_file.read_text())
            return d.get("rev", "?")
        except Exception:
            return rev_file.read_text().strip()[:16]
    return "untracked"

def agy_auth():
    if not shutil.which("agy", path=ENV["PATH"]):
        return "-"
    cli_dir = HOME / ".gemini" / "antigravity-cli"
    for tok in ("antigravity-oauth-token-unified", "oauth_creds.json", "google_accounts.json"):
        p = cli_dir / tok
        if p.exists() and p.stat().st_size > 0:
            return "ok"
    if sys.platform == "darwin" and (cli_dir / "installation_id").exists():
        return "keychain"
    return "no"

def pi_auth():
    parts = []
    auth_file = HOME / ".pi" / "agent" / "auth.json"
    if auth_file.exists():
        try:
            d = json.loads(auth_file.read_text())
            if isinstance(d, dict):
                for k in sorted(d.keys()):
                    if d[k] is not None:
                        parts.append(k)
        except Exception:
            pass
    if (HOME / ".pi" / "agent" / "exe-dev-llm-integration.json").exists():
        parts.append("exe-gw")
    return "+".join(parts) if parts else "no"

def claude_auth():
    if not shutil.which("claude", path=ENV["PATH"]):
        return "-"
    cj = HOME / ".claude.json"
    if cj.exists():
        try:
            d = json.loads(cj.read_text())
            if d.get("oauthAccount") or d.get("userID"):
                return "ok"
        except Exception:
            pass
    return "no"

def paseo_status():
    rc, out, _ = run(["pgrep", "-f", "paseo"])
    running = (rc == 0 and bool(out))
    cfg = HOME / ".paseo" / "config.json"
    n_prof = 0
    if cfg.exists():
        try:
            d = json.loads(cfg.read_text())
            n_prof = len(d.get("daemon", {}).get("agentProfiles", []))
        except Exception:
            pass
    if running:
        return f"up({n_prof}p)"
    return f"down({n_prof}p)" if cfg.exists() else "-"

def rex_status():
    exe = shutil.which("rex", path=ENV["PATH"])
    if not exe:
        return "-"
    rc, out, err = run([exe, "server", "status"], timeout=4)
    text = (out + "\n" + err).lower()
    if "tailscale" in text and "running" in text:
        return "ts:ok"
    if rc == 0 and "running" in text:
        return "local"
    return "off"

def check_drift():
    issues = []
    canonical = AGENTS / "SYSTEM.md"
    if not canonical.exists():
        issues.append("missing SYSTEM.md")
    else:
        for hname, hspec in sorted((HARNESS_CFG or {}).items()):
            if HOST_HARNESSES and hname not in HOST_HARNESSES:
                continue
            if not isinstance(hspec, dict):
                continue
            target_raw = hspec.get("instructionsTarget")
            if not target_raw:
                continue
            t = Path(os.path.expanduser(target_raw))
            if not t.is_symlink() or os.readlink(t) != str(canonical):
                issues.append(f"link:{t.name}")
    pi_enabled = (not HOST_HARNESSES) or ("pi" in HOST_HARNESSES)
    pi_c = (HARNESS_CFG or {}).get("pi") if isinstance(HARNESS_CFG, dict) else None
    if pi_enabled and isinstance(pi_c, dict):
        want_p = pi_c.get("defaultProvider")
        want_m = pi_c.get("defaultModel")
        if want_p or want_m:
            settings_target = pi_c.get("settingsTarget") or "~/.pi/agent/settings.json"
            pi_settings = Path(os.path.expanduser(settings_target))
            if pi_settings.exists():
                try:
                    d = json.loads(pi_settings.read_text())
                    if (want_p and d.get("defaultProvider") != want_p) or (want_m and d.get("defaultModel") != want_m):
                        issues.append("pi-model")
                except Exception:
                    issues.append("pi-json")
    return issues

def deadbolt_status():
    exe = shutil.which("deadbolt", path=ENV["PATH"])
    if not exe:
        return {"installed": False, "unlocked": False, "vaults": []}
    unlocked = False
    vaults = []
    rc, out, _ = run([exe, "status", "--json"], timeout=6)
    if rc == 0 and out:
        try:
            st = json.loads(out).get("status", {})
            unlocked = bool(st.get("unlocked"))
            vaults = [v.get("name") for v in st.get("vaults", []) if v.get("name")]
        except Exception:
            pass
    v_rc, v_out, _ = run([exe, "vault", "ls"], timeout=6)
    if v_rc == 0 and v_out:
        ls_vaults = []
        for line in v_out.splitlines():
            parts = line.strip().split()
            if parts:
                ls_vaults.append(parts[0])
        if ls_vaults:
            vaults = ls_vaults
    return {"installed": True, "unlocked": unlocked, "vaults": sorted(set(vaults))}

def shell_status():
    login_shell = ""
    try:
        import pwd
        login_shell = os.path.basename(pwd.getpwuid(os.getuid()).pw_shell or "")
    except Exception:
        pass
    if not login_shell:
        login_shell = os.path.basename(ENV.get("SHELL", ""))
    version = None
    if login_shell:
        exe = shutil.which(login_shell, path=ENV["PATH"])
        if exe:
            rc, out, err = run([exe, "--version"], timeout=4)
            text = out or err
            if text:
                line = text.splitlines()[0].strip()
                m = re.search(r"\d+\.\d+(?:\.\d+)?(?:-[\w.-]+)?", line)
                version = m.group(0) if m else line[:20]
    theme = None
    plugins = []
    zshrc = HOME / ".zshrc"
    if login_shell == "zsh" and zshrc.is_file():
        try:
            in_plugins = False
            plugin_buf = []
            for raw in zshrc.read_text(errors="ignore").splitlines():
                stripped = raw.strip()
                if not in_plugins:
                    if stripped.startswith("ZSH_THEME="):
                        val = stripped.split("=", 1)[1].split("#", 1)[0].strip().strip('"').strip("'")
                        if val:
                            theme = val
                    elif stripped.startswith("plugins=("):
                        rest = stripped[len("plugins=("):]
                        if ")" in rest:
                            inner = rest.split(")", 1)[0]
                            plugins = [p.strip().strip('"').strip("'") for p in inner.split() if p.strip().strip('"').strip("'")]
                        else:
                            in_plugins = True
                            plugin_buf.append(rest.split("#", 1)[0])
                else:
                    if ")" in stripped:
                        plugin_buf.append(stripped.split(")", 1)[0])
                        inner = " ".join(plugin_buf)
                        plugins = [p.strip().strip('"').strip("'") for p in inner.split() if p.strip().strip('"').strip("'")]
                        in_plugins = False
                    else:
                        plugin_buf.append(stripped.split("#", 1)[0])
        except Exception:
            pass
    return {
        "default": login_shell or None,
        "version": version,
        "theme": theme,
        "plugins": plugins,
    }

def _load_mcp_names(path):
    if not path.exists():
        return {}
    try:
        d = json.loads(path.read_text())
        s = d.get("mcpServers") or {}
        return s if isinstance(s, dict) else {}
    except Exception:
        return {}

def mcp_status():
    raw_canonical = _load_mcp_names(AGENTS / "mcp.json")
    canonical = {}
    excluded_canonical = set()
    for name, spec in raw_canonical.items():
        scope = spec.get("hosts") if isinstance(spec, dict) else None
        if matches_mcp_host_scope(scope, HOST_NAME):
            canonical[name] = spec
        else:
            excluded_canonical.add(name)

    harness_cfgs = {}
    for hname, hspec in sorted((HARNESS_CFG or {}).items()):
        if HOST_HARNESSES and hname not in HOST_HARNESSES:
            continue
        if not isinstance(hspec, dict):
            continue
        target = hspec.get("mcpTarget")
        if target:
            harness_cfgs[hname] = _load_mcp_names(Path(os.path.expanduser(target)))

    all_names = set(canonical.keys())
    for hmap in harness_cfgs.values():
        for k in hmap.keys():
            if k not in excluded_canonical:
                all_names.add(k)
    all_names = sorted(all_names)

    servers = {}
    for name in all_names:
        spec = canonical.get(name)
        if not spec:
            for hmap in harness_cfgs.values():
                if name in hmap:
                    spec = hmap[name]
                    break
        spec = spec or {}
        if isinstance(spec, dict) and (spec.get("url") or spec.get("serverUrl")):
            transport = "http"
            bin_ok = True
        else:
            transport = "stdio"
            cmd = spec.get("command", "") if isinstance(spec, dict) else ""
            if not cmd:
                bin_ok = False
            elif cmd == "~" or cmd.startswith("~/") or "/" in cmd:
                expanded = os.path.expanduser(cmd)
                bin_ok = os.path.isfile(expanded) and os.access(expanded, os.X_OK)
            else:
                bin_ok = shutil.which(cmd, path=ENV["PATH"]) is not None
        harnesses = {}
        for hname, hmap in harness_cfgs.items():
            if name in hmap:
                harnesses[hname] = "enabled"
        servers[name] = {
            "transport": transport,
            "binOk": bin_ok,
            "harnesses": harnesses,
        }

    from concurrent.futures import ThreadPoolExecutor

    pi_cfg = harness_cfgs.get("pi") or {}
    agy_cfg = harness_cfgs.get("agy") or {}
    claude_cfg = harness_cfgs.get("claude") or {}

    def _probe_pi():
        pi_exe = shutil.which("pi", path=ENV["PATH"])
        if not (pi_exe and pi_cfg):
            return
        rc, out, _ = run([pi_exe, "mcp", "list", "--json"], timeout=8)
        if rc == 0 and out:
            try:
                j = json.loads(out)
                for row in j.get("servers") or []:
                    nm = row.get("name")
                    if not nm or nm not in servers:
                        continue
                    st = (row.get("state") or "").lower()
                    if st == "connected":
                        servers[nm]["harnesses"]["pi"] = "ok"
                    elif st == "needs-auth":
                        servers[nm]["harnesses"]["pi"] = "auth"
                    elif st:
                        servers[nm]["harnesses"]["pi"] = "err"
            except Exception:
                pass

    def _probe_agy():
        agy_exe = shutil.which("agy", path=ENV["PATH"])
        if not (agy_exe and agy_cfg):
            return
        rc, out, _ = run([agy_exe, "mcp", "list"], timeout=5)
        if rc == 0 and out:
            for line in out.splitlines()[1:]:
                parts = line.split()
                if len(parts) >= 3 and parts[0] in servers:
                    st = parts[2].lower()
                    servers[parts[0]]["harnesses"]["agy"] = "disabled" if st == "disabled" else "enabled"

    def _probe_claude():
        claude_exe = shutil.which("claude", path=ENV["PATH"])
        if not (claude_exe and claude_cfg):
            return
        rc, out, _ = run([claude_exe, "mcp", "list"], timeout=8, cwd=str(HOME))
        if rc == 0 and out:
            for line in out.splitlines():
                if ":" not in line or line.startswith("Checking "):
                    continue
                nm = line.split(":", 1)[0].strip()
                if nm not in servers:
                    continue
                low = line.lower()
                if "connected" in low:
                    servers[nm]["harnesses"]["claude"] = "ok"
                elif "not checked" in low or "not trusted" in low:
                    servers[nm]["harnesses"]["claude"] = "untrusted"
                elif "needs auth" in low or "auth" in low:
                    servers[nm]["harnesses"]["claude"] = "auth"
                elif "failed" in low or "error" in low or "disconnected" in low:
                    servers[nm]["harnesses"]["claude"] = "err"

    with ThreadPoolExecutor(max_workers=3) as pool:
        futs = [pool.submit(_probe_pi), pool.submit(_probe_agy), pool.submit(_probe_claude)]
        for f in futs:
            try:
                f.result(timeout=10)
            except Exception:
                pass

    return {"servers": servers}

def eas_auth():
    p = HOME / ".expo" / "state.json"
    if not p.exists():
        return "no"
    try:
        d = json.loads(p.read_text())
        auth = d.get("auth") or {}
        if auth.get("sessionSecret"):
            u = auth.get("username")
            return u if u else "ok"
    except Exception:
        pass
    return "no"

def tools_status():
    out = {}
    tools = TOOLS_CFG or {}
    if not isinstance(tools, dict):
        return out
    for name, spec in tools.items():
        if not isinstance(spec, dict):
            continue
        if HOST_NAME and not matches_host_scope(spec.get("hosts"), HOST_NAME):
            continue
        files = spec.get("files") or []
        state = "ok"
        detail = ""
        for f in files:
            if not isinstance(f, dict):
                continue
            file_hosts = f.get("hosts")
            if HOST_NAME and file_hosts is not None and not matches_host_scope(file_hosts, HOST_NAME):
                continue
            target = Path(os.path.expanduser(f.get("target", "")))
            if not target.exists():
                state = "missing"
                detail = f.get("target", "")
                break
            mode_str = f.get("mode")
            if mode_str:
                try:
                    want_mode = int(mode_str, 8)
                    have_mode = target.stat().st_mode & 0o777
                    if have_mode != want_mode:
                        state = "drifted"
                        detail = f"mode {oct(have_mode)} != {mode_str}"
                        break
                except Exception:
                    pass
            fmt = f.get("format")
            if fmt == "file":
                src = AGENTS / (f.get("source") or "")
                if src.is_file():
                    h1 = hashlib.sha256(src.read_bytes()).hexdigest()
                    h2 = hashlib.sha256(target.read_bytes()).hexdigest()
                    if h1 != h2:
                        state = "drifted"
                        detail = "hash mismatch"
                        break
            elif fmt in ("json", "json-merge"):
                try:
                    parsed = json.loads(target.read_text())
                    if parsed is None or (isinstance(parsed, (list, dict)) and len(parsed) == 0):
                        state = "drifted"
                        detail = "empty json"
                        break
                except Exception:
                    state = "drifted"
                    detail = "invalid json"
                    break
            elif fmt in ("toml", "toml-merge"):
                raw = target.read_text()
                content = f.get("content") or {}
                if isinstance(content, dict):
                    for k in content.keys():
                        if not re.search(rf"(?m)^\s*{re.escape(k)}\s*=", raw):
                            state = "drifted"
                            detail = f"missing key {k}"
                            break
                    if state != "ok":
                        break
        entry = {"status": state}
        if detail:
            entry["detail"] = detail
        out[name] = entry
    return out

versions_map = {}
for bin_name, v_args in collect_probe_targets():
    versions_map[bin_name] = first_version(bin_name, tuple(v_args))

result = {
    "os": HOST_OS,
    "agents_rev": agents_rev(),
    "shell": shell_status(),
    "versions": versions_map,
    "auth": {
        "agy": agy_auth(),
        "pi": pi_auth(),
        "claude": claude_auth(),
        "eas": eas_auth(),
    },
    "services": {
        "paseo": paseo_status(),
        "rex": rex_status(),
    },
    "deadbolt": deadbolt_status(),
    "mcp": mcp_status(),
    "tools": tools_status(),
    "drift": check_drift(),
}
print(json.dumps(result))
"##;

const COMBINED_EXTRA: &str = r#"
def _probe_usage():
    if _PROBE_REQ.get("paseo_enabled", True):
        exe = shutil.which("paseo", path=ENV["PATH"])
        if exe:
            rc, out, err = run([exe, "usage", "--json"], timeout=6)
            if rc == 0:
                try:
                    return {"source": "paseo", "raw": json.loads(out)}
                except Exception:
                    pass
    agy_exe = shutil.which("agy", path=ENV["PATH"])
    if agy_exe:
        rc, out, err = run([agy_exe, "usage", "--json"], timeout=8)
        if rc == 0:
            try:
                return {"source": "agy", "raw": json.loads(out)}
            except Exception as e:
                return {"error": f"invalid agy usage json: {e}"}
        return {"error": (err or out or f"agy exit {rc}").splitlines()[-1][:160]}
    return {"error": "no usage collector available"}

def _probe_projects():
    disk = {}
    for item in _PROBE_REQ.get("expected", []):
        pname = item["name"]
        dest = item["dest"]
        is_dir = os.path.isdir(dest)
        is_git = os.path.isdir(os.path.join(dest, ".git"))
        origin = ""
        sha = ""
        branch = ""
        subject = ""
        commit_ts = 0
        dirty = False
        if is_git:
            r_rc, r_out, _ = run(["git", "-C", dest, "remote", "get-url", "origin"], timeout=2)
            origin = r_out if r_rc == 0 else ""
            l_rc, l_out, _ = run(["git", "-C", dest, "log", "-1", "--format=%h\x1f%ct\x1f%s"], timeout=2)
            if l_rc == 0 and l_out:
                parts = l_out.split("\x1f", 2)
                if len(parts) == 3:
                    sha = parts[0].strip()
                    try:
                        commit_ts = int(parts[1].strip())
                    except Exception:
                        commit_ts = 0
                    subject = parts[2].strip()[:90]
            b_rc, b_out, _ = run(["git", "-C", dest, "rev-parse", "--abbrev-ref", "HEAD"], timeout=2)
            branch = b_out.strip() if b_rc == 0 else ""
            s_rc, s_out, _ = run(["git", "-C", dest, "status", "--porcelain", "-uno"], timeout=2)
            dirty = (s_rc == 0 and bool(s_out.strip()))
        disk[pname] = {
            "dest": dest, "is_dir": is_dir, "is_git": is_git, "origin": origin,
            "sha": sha, "branch": branch, "subject": subject, "commit_ts": commit_ts, "dirty": dirty,
        }
    return {"disk": disk}

bundle = {
    "status": result,
    "usage": _probe_usage(),
    "projects": _probe_projects(),
}
print(json.dumps(bundle))
"#;

pub static COMBINED_PROBE_SCRIPT: LazyLock<String> =
    LazyLock::new(|| PROBE_SCRIPT.replacen("print(json.dumps(result))", COMBINED_EXTRA, 1));

#[cfg(test)]
mod tests {
    use super::PROBE_SCRIPT;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn python_probe_mcp_portable_paths_host_scope_and_harnesses() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "fleet-ui-probe-{}-{nonce}",
            std::process::id()
        ));
        let agents = home.join(".agents");
        let local_bin = home.join(".local/bin");
        let custom_bin = home.join("bin");
        fs::create_dir_all(&agents).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&custom_bin).unwrap();

        let bare_exe = local_bin.join("acme-bare-mcp");
        fs::write(&bare_exe, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bare_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let tilde_exe = custom_bin.join("acme-tilde-mcp");
        fs::write(&tilde_exe, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&tilde_exe, fs::Permissions::from_mode(0o755)).unwrap();

        fs::write(
            agents.join("mcp.json"),
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "bare-srv": { "command": "acme-bare-mcp", "args": ["mcp"] },
                    "tilde-srv": { "command": "~/bin/acme-tilde-mcp" },
                    "host-a-only": { "hosts": ["host-a"], "command": "acme-bare-mcp" },
                    "missing-srv": { "command": "nonexistent-acme-mcp-bin" }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // Seed harness configs including claude on disk.
        let pi_dir = home.join(".pi/agent");
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(
            pi_dir.join("mcp.json"),
            r#"{"mcpServers":{"bare-srv":{"command":"acme-bare-mcp"},"tilde-srv":{"command":"~/bin/acme-tilde-mcp"}}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"bare-srv":{"command":"acme-bare-mcp"},"host-a-only":{"command":"acme-bare-mcp"}}}"#,
        )
        .unwrap();

        let req = json!({
            "host_name": "host-b",
            "host_harnesses": ["pi"],
            "all_harnesses": ["pi", "claude"],
            "versions": {},
            "harness": {
                "pi": { "mcpTarget": "~/.pi/agent/mcp.json" },
                "claude": { "mcpTarget": "~/.claude.json" }
            },
            "tools": {}
        })
        .to_string();

        let out = Command::new("python3")
            .args(["-c", PROBE_SCRIPT, &req])
            .env("HOME", &home)
            .output()
            .expect("run python3 probe");
        assert!(
            out.status.success(),
            "probe failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let parsed: Value =
            serde_json::from_slice(&out.stdout).expect("parse probe stdout json");
        let servers = parsed["mcp"]["servers"].as_object().expect("mcp.servers");

        assert_eq!(servers["bare-srv"]["binOk"], true);
        assert_eq!(servers["tilde-srv"]["binOk"], true);
        assert_eq!(servers["missing-srv"]["binOk"], false);
        assert!(
            !servers.contains_key("host-a-only"),
            "host-scoped server must be omitted on host-b"
        );
        assert!(
            servers["bare-srv"]["harnesses"].get("claude").is_none(),
            "claude must not be probed/reported when not in host_harnesses"
        );
        assert!(servers["bare-srv"]["harnesses"].get("pi").is_some());

        let _ = fs::remove_dir_all(&home);
    }
}
