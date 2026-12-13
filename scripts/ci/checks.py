#!/usr/bin/env python3
"""rupsd CI checks that cargo itself does not run: the driver-agnostic
boundary, the wire protocols and the dependency rules (see docs/CONTRIBUTING.md,
"CI checks").

Usage: checks.py agnostic | protocol | deps | contracts | selftest | all
(`contracts` checks the event names against docs/reference.md, `## Events`.)

Non-test code means files under crates/*/src, excluding `tests.rs`,
`tests/` directories, and everything from the first `#[cfg(test)]` line
of a file to its end (test modules sit at the bottom of a file).

Exemptions live in scripts/ci/exemptions.txt, one per line:
    <path relative to repo root>: <regex> # <comment, required>
"""
import json
import pathlib
import re
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
CORE = ["rupsd-types", "rupsd-model", "rupsd-policy"]
IMPL_PREFIXES = ("rupsd-driver-", "rupsd-action-", "rupsd-output-")
IO_OWNERS = {"nusb": "rupsd-driver-hid", "zbus": "rupsd-action-host", "rumqttc": "rupsd-output-mqtt", "rustls": "rupsd-output-mqtt"}
CORE_BANNED_IO = ["tokio", "nusb", "zbus", "rumqttc", "rustls"]
PROTOCOL_RE = re.compile(
    r"\bhid\b|\busb\b|nusb|logind|polkit|systemd|StartUnit|\bD-?Bus\b|zbus|\bmqtt\b|homeassistant|device_class|\bretain\b|\bnut\b|\bupsd\b|\bupsmon\b|\bupsc\b",
    re.IGNORECASE,
)


def load_exemptions():
    path = ROOT / "scripts/ci/exemptions.txt"
    out = []
    if not path.exists():
        return out
    for n, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if " # " not in line:
            sys.exit(f"exemptions.txt:{n}: every entry needs a ' # comment'")
        entry, _ = line.split(" # ", 1)
        file, _, pattern = entry.partition(": ")
        if not pattern:
            sys.exit(f"exemptions.txt:{n}: expected '<path>: <regex> # <comment>'")
        out.append((file.strip(), re.compile(pattern.strip())))
    return out


def non_test_lines(path):
    for n, line in enumerate(path.read_text().splitlines(), 1):
        if line.strip().startswith("#[cfg(test)]"):
            return
        stripped = line.split("//", 1)[0] if not line.lstrip().startswith("//") else ""
        # Doc and line comments are not code; only check code text.
        yield n, stripped


def package_name(crate_dir):
    """The package name in a crate's Cargo.toml (directories drop the rupsd- prefix)."""
    with open(crate_dir / "Cargo.toml", "rb") as f:
        return tomllib.load(f)["package"]["name"]


def source_files(crates=None):
    for src in sorted((ROOT / "crates").glob("*/src")):
        crate = package_name(src.parent)
        if crates is not None and crate not in crates:
            continue
        for f in sorted(src.rglob("*.rs")):
            rel = f.relative_to(ROOT)
            if f.name == "tests.rs" or "tests" in rel.parts[3:-1]:
                continue
            yield crate, f


def scan(pattern, crates, exemptions, label):
    failures = []
    for _crate, f in source_files(crates):
        rel = str(f.relative_to(ROOT))
        for n, line in non_test_lines(f):
            for m in pattern.finditer(line):
                if any(rel == p and rx.search(line) for p, rx in exemptions):
                    continue
                failures.append(f"{rel}:{n}: {label} '{m.group(0)}': {line.strip()}")
    return failures


def database_terms():
    """Hex VIDs and vendor names from profiles/ (and fixture directory
    names, so the check bites before the first profile exists)."""
    vids, names = set(), set()
    for p in (ROOT / "profiles").rglob("*.yaml"):
        text = p.read_text()
        for m in re.finditer(r"\bvid:\s*(0x[0-9a-fA-F]{4})", text):
            vids.add(m.group(1).lower())
        for m in re.finditer(r"manufacturer:\s*\"?([A-Za-z][\w-]+)", text):
            names.add(m.group(1))
        for m in re.finditer(r"model_name:\s*\"?([A-Za-z][\w-]+)", text):
            names.add(m.group(1))
    for d in (ROOT / "fixtures").glob("*/*"):
        m = re.match(r"^([0-9a-f]{4})-[0-9a-f]{4}(-[a-z0-9-]+)?$", d.name)
        if m:
            vids.add("0x" + m.group(1))
    vids.discard("0xffff")
    return sorted(vids), sorted(names)


def check_agnostic(exemptions):
    vids, names = database_terms()
    parts = [re.escape(v) for v in vids] + [r"\b" + re.escape(n) + r"\b" for n in names]
    if not parts:
        return []
    rx = re.compile("|".join(parts), re.IGNORECASE)
    return scan(rx, None, exemptions, "vendor term")


def check_protocol(exemptions):
    return scan(PROTOCOL_RE, CORE, exemptions, "protocol term")


def normal_deps(crate):
    out = subprocess.run(
        ["cargo", "tree", "-p", crate, "-e", "normal", "--prefix", "none", "--format", "{p}"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    names = set()
    for line in out.splitlines():
        if line.strip():
            names.add(line.split()[0])
    names.discard(crate)
    return names


def check_deps():
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout)
    crates = [p["name"] for p in meta["packages"]]
    failures = []
    for c in crates:
        deps = normal_deps(c)
        internal = {d for d in deps if d.startswith("rupsd")}
        if c in CORE:
            for bad in CORE_BANNED_IO:
                if bad in deps:
                    failures.append(f"{c}: core crate depends on I/O crate {bad}")
            for d in internal:
                if d.startswith(IMPL_PREFIXES) or d == "rupsd":
                    failures.append(f"{c}: core crate depends on {d}")
        if c.startswith(IMPL_PREFIXES):
            for d in internal:
                if d not in CORE:
                    failures.append(f"{c}: implementation crate depends on {d}")
        if c != "rupsd":
            for io, owner in IO_OWNERS.items():
                if io in deps and c != owner:
                    failures.append(f"{c}: depends on {io}, which only {owner} may use")
    return failures


EVENT_RS = "crates/types/src/event.rs"


def contract_names(text):
    """Event names of the `## Events` table in docs/reference.md."""
    sec = text.split("## Events", 1)[1].split("\n## ", 1)[0]
    return set(re.findall(r"^\| `([a-z_]+)` \|", sec, re.MULTILINE))


def event_source(text):
    """({Variant: as_str string}, {Variant in EventName::ALL}) of event.rs."""
    as_str = dict(re.findall(r'EventName::(\w+) => "([a-z_]+)"', text))
    block = text.split("ALL:", 1)[1].split("];", 1)[0]
    return as_str, set(re.findall(r"EventName::(\w+)", block))


def parse_pending(text):
    """({name: reason}, [errors]) of contracts-pending.txt (events
    that docs/reference.md lists but no code emits yet)."""
    names, errs = {}, []
    for n, line in enumerate(text.splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        name, sep, reason = line.partition(" # ")
        if not sep or not reason.strip():
            errs.append(f"contracts-pending.txt:{n}: expected '<name> # <reason>'")
        else:
            names[name.strip()] = reason.strip()
    return names, errs


def pending_errors(pending, table, emitted):
    errs = []
    for name in sorted(pending):
        if name not in table:
            errs.append(f"{name}: in contracts-pending.txt but not in the events table")
        elif name in emitted:
            errs.append(f"{name}: is emitted in code, remove it from contracts-pending.txt")
    for name in sorted(table - emitted - set(pending)):
        errs.append(f"{name}: never emitted and not in contracts-pending.txt")
    return errs


def literal_failures(rel, n, line, table, exemptions):
    """Event-name literals on a line. An exemption covers only the literal
    inside the span of its own regex match, in its own file."""
    out = []
    spans = [m.span() for p, rx in exemptions if p == rel for m in rx.finditer(line)]
    for m in re.finditer(r'"(' + "|".join(sorted(table)) + r')"', line):
        if any(s <= m.start() and m.end() <= e for s, e in spans):
            continue
        out.append(f"{rel}:{n}: event name literal {m.group(0)}, "
                   f"use EventName: {line.strip()}")
    return out


def events_fn_names(text):
    """{fn name: {EventName variants it builds, directly or through other
    fns of the same file}} of the non-test part of events.rs."""
    code = text.split("#[cfg(test)]", 1)[0]
    parts = re.split(r"^(?:pub(?:\([a-z]+\))? )?fn (\w+)", code, flags=re.MULTILINE)
    bodies = {parts[i]: parts[i + 1] for i in range(1, len(parts) - 1, 2)}
    direct = {f: set(re.findall(r"EventName::(\w+)", b)) for f, b in bodies.items()}
    calls = {f: {g for g in bodies if g != f and re.search(r"(?<![\w.])" + g + r"\(", b)}
             for f, b in bodies.items()}
    full = {f: set(v) for f, v in direct.items()}
    for _ in bodies:
        for f in bodies:
            for g in calls[f]:
                full[f] |= full[g]
    return full


def wired_variants(events_text, other_code):
    """Variants used from non-test code outside events.rs and event.rs:
    named directly, or built by an events.rs function that is called."""
    out = set(re.findall(r"EventName::(\w+)", other_code))
    for f, variants in events_fn_names(events_text).items():
        if re.search(r"(?<![\w.])" + f + r"\(", other_code):
            out |= variants
    return out


def check_contracts(exemptions):
    table = contract_names((ROOT / "docs/reference.md").read_text())
    as_str, all_ = event_source((ROOT / EVENT_RS).read_text())
    failures = []
    if set(as_str.values()) != table:
        failures.append(f"{EVENT_RS}: as_str names differ from docs/reference.md: "
                        f"{sorted(set(as_str.values()) ^ table)}")
    if all_ != set(as_str):
        failures.append(f"{EVENT_RS}: EventName::ALL differs from the variants: "
                        f"{sorted(all_ ^ set(as_str))}")
    pending, errs = parse_pending((ROOT / "scripts/ci/contracts-pending.txt").read_text())
    failures += errs
    events_rs = "crates/rupsd/src/events.rs"
    other = []
    for _crate, f in source_files():
        rel = str(f.relative_to(ROOT))
        if rel == EVENT_RS:
            continue
        for n, line in non_test_lines(f):
            failures += literal_failures(rel, n, line, table, exemptions)
            if rel != events_rs:
                other.append(line)
    wired = wired_variants((ROOT / events_rs).read_text(), "\n".join(other))
    emitted = {as_str[v] for v in wired if v in as_str}
    failures += pending_errors(pending, table, emitted)
    return failures


def selftest():
    """Unit tests of the events-table parsing and the pending-list rules."""
    table = "## Events\n| Event | S |\n|---|---|\n| `a_b` | host |\n| `c` | device |\n## Hooks\n| `zz` |"
    assert contract_names(table) == {"a_b", "c"}, contract_names(table)
    src = 'ALL: [EventName; 2] = [\n EventName::AB,\n EventName::C,\n];\n' \
          'match self {\n EventName::AB => "a_b",\n EventName::C => "c",\n}'
    as_str, all_ = event_source(src)
    assert as_str == {"AB": "a_b", "C": "c"} and all_ == {"AB", "C"}, (as_str, all_)
    assert event_source(src.replace(" EventName::C,\n];", "];"))[1] == {"AB"}
    ok = parse_pending("# c\n\nconfig_invalid # needs config loading\n")
    assert ok == ({"config_invalid": "needs config loading"}, []), ok
    names, errs = parse_pending("x\ny #   \n")
    assert names == {} and len(errs) == 2, (names, errs)
    # pending entries must be unemitted, known names; emitted names need no entry
    errs = pending_errors({"a": "r", "b": "r", "zz": "r"}, {"a", "b", "c"}, {"b", "c"})
    assert any("b" in e and "emitted" in e for e in errs), errs
    assert any("zz" in e for e in errs), errs
    assert not any(e.startswith("a") for e in errs), errs
    errs = pending_errors({}, {"a", "c"}, {"c"})
    assert errs == ["a: never emitted and not in contracts-pending.txt"], errs
    ex = [("f.rs", re.compile(r'Rule::X => "comms_lost"'))]
    tb = {"comms_lost", "on_line"}
    assert not literal_failures("f.rs", 1, 'Rule::X => "comms_lost",', tb, ex)
    assert literal_failures("f.rs", 1, 'Rule::X => "comms_lost", "on_line"', tb, ex)
    assert literal_failures("f.rs", 2, 'y = "comms_lost";', tb, ex)
    assert literal_failures("g.rs", 1, 'Rule::X => "comms_lost",', tb, ex)
    ev = ('pub fn a() { host(EventName::A) }\nfn helper() { host(EventName::B) }\n'
          'pub fn both() { a(); helper() }\npub fn c() { host(EventName::C) }\n'
          '#[cfg(test)]\nmod tests { fn t() { EventName::T } }')
    assert wired_variants(ev, "x::a(1)") == {"A"}
    assert wired_variants(ev, "both()") == {"A", "B"}
    assert wired_variants(ev, "let n = EventName::C;") == {"C"}
    assert wired_variants(ev, "nothing()") == set()
    assert wired_variants(ev, "o.a(1)") == set()  # a method of another type
    for word in ("nut", "upsd", "upsmon", "upsc", "mqtt", "systemd", "polkit", "StartUnit",
                 "D-Bus", "dbus", "DBus"):
        assert PROTOCOL_RE.search(f"the {word} side"), word
    assert not PROTOCOL_RE.search("a minute, a unit, a rebuttal, instruction")
    print("checks.py selftest: ok")


def main():
    what = sys.argv[1] if len(sys.argv) > 1 else "all"
    exemptions = load_exemptions()
    failures = []
    if what in ("agnostic", "all"):
        failures += check_agnostic(exemptions)
    if what in ("protocol", "all"):
        failures += check_protocol(exemptions)
    if what in ("deps", "all"):
        failures += check_deps()
    if what in ("contracts", "all"):
        failures += check_contracts(exemptions)
    if what in ("selftest", "all"):
        selftest()
    if what == "selftest":
        return
    if what not in ("agnostic", "protocol", "deps", "contracts", "all"):
        sys.exit(__doc__)
    for f in failures:
        print(f)
    if failures:
        sys.exit(1)
    print(f"checks.py {what}: ok")


if __name__ == "__main__":
    main()
