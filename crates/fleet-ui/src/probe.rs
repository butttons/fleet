use std::sync::LazyLock;

/// Tools eligible for `fleet upgrade --only <tool>` hints in doctor alerts.
pub fn is_upgrade_tool(tool: &str) -> bool {
    matches!(
        tool,
        "pi" | "agy" | "claude" | "paseo" | "rex" | "opencode" | "deadbolt"
    )
}

/// Cross-platform host probe script (parity with `cli/internal/status/status.go`).
pub const PROBE_SCRIPT: &str = r##"
import json, os, re, shutil, subprocess, sys
from pathlib import Path

HOME = Path.home()
AGENTS = HOME / ".agents"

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

def run(cmd, timeout=4):
    try:
        p = subprocess.run(cmd, env=ENV, capture_output=True, text=True, timeout=timeout)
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
            if "opencode-go" in d:
                parts.append("opencode-go")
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
        for t in [
            HOME / ".gemini" / "GEMINI.md",
            HOME / ".claude" / "CLAUDE.md",
            HOME / ".codex" / "AGENTS.md",
            HOME / ".pi" / "agent" / "AGENTS.md",
        ]:
            if not t.is_symlink() or os.readlink(t) != str(canonical):
                issues.append(f"link:{t.name}")
    pi_settings = HOME / ".pi" / "agent" / "settings.json"
    if pi_settings.exists():
        try:
            d = json.loads(pi_settings.read_text())
            want_p, want_m = "opencode-go", "deepseek-v4.1-flash"
            fc = AGENTS / "fleet.json"
            if fc.exists():
                pi_c = json.loads(fc.read_text()).get("harness", {}).get("pi", {})
                want_p = pi_c.get("defaultProvider", want_p)
                want_m = pi_c.get("defaultModel", want_m)
            if d.get("defaultProvider") != want_p or d.get("defaultModel") != want_m:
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
    if zshrc.is_file():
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
    canonical = _load_mcp_names(AGENTS / "mcp.json")
    pi_cfg = _load_mcp_names(HOME / ".pi" / "agent" / "mcp.json")
    agy_cfg = _load_mcp_names(HOME / ".gemini" / "config" / "mcp_config.json")
    claude_cfg = _load_mcp_names(HOME / ".claude.json")

    servers = {}
    all_names = sorted(set(canonical) | set(pi_cfg) | set(agy_cfg) | set(claude_cfg))
    for name in all_names:
        spec = canonical.get(name) or pi_cfg.get(name) or agy_cfg.get(name) or claude_cfg.get(name) or {}
        if isinstance(spec, dict) and (spec.get("url") or spec.get("serverUrl")):
            transport = "http"
            bin_ok = True
        else:
            transport = "stdio"
            cmd = spec.get("command", "") if isinstance(spec, dict) else ""
            if not cmd:
                bin_ok = False
            elif "/" in cmd:
                bin_ok = os.path.exists(cmd)
            else:
                bin_ok = shutil.which(cmd, path=ENV["PATH"]) is not None
        harnesses = {}
        if name in pi_cfg:
            harnesses["pi"] = "enabled"
        if name in agy_cfg:
            harnesses["agy"] = "enabled"
        if name in claude_cfg:
            harnesses["claude"] = "enabled"
        servers[name] = {
            "transport": transport,
            "binOk": bin_ok,
            "harnesses": harnesses,
        }

    from concurrent.futures import ThreadPoolExecutor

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
        rc, out, _ = run([claude_exe, "mcp", "list"], timeout=8)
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
    import hashlib
    out = {}
    fj = AGENTS / "fleet.json"
    if not fj.exists():
        return out
    try:
        cfg = json.loads(fj.read_text())
    except Exception:
        return out
    tools = cfg.get("tools") or {}
    for name, spec in tools.items():
        files = spec.get("files") or []
        state = "ok"
        detail = ""
        for f in files:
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

result = {
    "agents_rev": agents_rev(),
    "shell": shell_status(),
    "versions": {
        "paseo": first_version("paseo"),
        "pi": first_version("pi"),
        "agy": first_version("agy"),
        "claude": first_version("claude"),
        "rex": first_version("rex", ("version",)),
        "tape": first_version("tape"),
        "dora": first_version("dora"),
        "mote": first_version("mote"),
        "gh": first_version("gh"),
        "opencode": first_version("opencode"),
        "deadbolt": first_version("deadbolt"),
        "node": first_version("node"),
        "rustc": first_version("rustc"),
        "go": first_version("go", ("version",)),
        "pnpm": first_version("pnpm"),
        "bun": first_version("bun"),
        "uv": first_version("uv"),
        "rg": first_version("rg"),
        "fd": first_version("fd"),
        "tmux": first_version("tmux", ("-V",)),
        "sqlite3": first_version("sqlite3"),
        "python3": first_version("python3"),
        "cf": first_version("cf"),
        "jq": first_version("jq"),
        "playwright-cli": first_version("playwright-cli"),
        "biome": first_version("biome"),
        "obi": first_version("obi"),
        "eas": first_version("eas"),
    },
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
_PROBE_REQ = json.loads(sys.argv[1]) if len(sys.argv) > 1 else {"expected": [], "paseo_enabled": True}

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
