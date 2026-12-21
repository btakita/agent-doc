#!/usr/bin/env python3
"""Fail release verification on missing editor coverage or required capability drift.

Also owns the human-readable editor parity tables in README.md and
editors/PARITY.md, generated from editors/plugin-parity.tsv (`--write`).
"""

import argparse
from pathlib import Path
import tempfile
import tomllib


def rows(path: Path, width: int) -> list[list[str]]:
    result = []
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != width or any(not field.strip() for field in fields):
            raise ValueError(f"{path}:{number}: expected {width} nonempty tab-separated fields")
        result.append(fields)
    return result


# The last release whose binary carried no bridge-tier client. From the next
# one on, the binary carries editors/nvim, editors/emacs and editors/vim
# (`agent-doc plugin install`, EDITOR-API.md section 4.1), so each release row
# must say what it changed in each of those clients, or that the client is
# unchanged (PARITY.md), never "Not shipped.".
LAST_RELEASE_WITHOUT_BRIDGE_CLIENTS = (0, 35, 608)
BRIDGE_CLIENT_COLUMNS = {"nvim": 5, "emacs": 6, "vim": 7}


def version_key(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("-")[0].split("."))


def bridge_client_problems(releases: list[list[str]]) -> list[str]:
    """Release rows after the bridge clients shipped that still say a client is not shipped."""
    problems = []
    for row in releases:
        if version_key(row[0]) <= LAST_RELEASE_WITHOUT_BRIDGE_CLIENTS:
            continue
        for client, column in BRIDGE_CLIENT_COLUMNS.items():
            if row[column].strip().rstrip(".").lower() == "not shipped":
                problems.append(
                    f"release {row[0]} ships the {client} client (agent-doc plugin install {client}), "
                    f"but its {client} cell says {row[column]!r}; record what the release changed "
                    f"in editors/{client}/ or the bridge, or that the client is unchanged"
                )
    return problems


# plugin-parity.tsv states (its header). `not_applicable` is a decision that
# the capability does not fit how an editor is hosted: like `staged`, it never
# advertises the capability, and it never satisfies a required capability.
ADVERTISED_STATES = {"supported", "conditional"}
CAPABILITY_STATES = ADVERTISED_STATES | {"staged", "not_applicable"}


def capability_problems(capabilities: list[list[str]]) -> list[str]:
    """plugin-parity.tsv rows with a state the matrix does not define, or a required capability JetBrains or VS Code lacks."""
    problems = []
    for feature, requirement, jetbrains, vscode, zed, nvim, emacs, vim in capabilities:
        if requirement == "required":
            for editor, status in [("JetBrains", jetbrains), ("VS Code", vscode)]:
                if status not in ADVERTISED_STATES:
                    problems.append(f"required capability {feature} is {status} in {editor}")
        for editor, status in [("Zed", zed), ("Neovim", nvim), ("Emacs", emacs), ("Vim", vim)]:
            if status not in CAPABILITY_STATES:
                problems.append(f"invalid {editor} capability status for {feature}: {status}")
    return problems


# The human-readable parity tables are generated from plugin-parity.tsv into
# README.md (summary) and editors/PARITY.md (detail), between these markers.
# `--write` regenerates them; the default run and `--check-docs` refuse a stale
# or hand-edited block (PARITY.md, "Capability matrix").
EDITOR_COLUMNS = [
    ("jetbrains", "JetBrains"),
    ("vscode", "VS Code"),
    ("zed", "Zed"),
    ("nvim", "Neovim"),
    ("emacs", "Emacs"),
    ("vim", "Vim"),
]

# Every plugin-parity.tsv feature needs a plain-language title and summary here;
# a feature without one (or a title for a feature the TSV no longer has) fails
# the check, so a new capability row cannot reach the docs undescribed.
FEATURE_TEXT = {
    "operator_text_authority_v1": (
        "Operator text authority",
        "The editor reports the complete text it shows, and which edits the operator made, so agent writes never overwrite operator typing.",
    ),
    "lazily_transport_receipts_v1": (
        "Delivery receipts",
        "The editor confirms each agent write it receives, so agent-doc can prove the write became visible.",
    ),
    "bounded_editor_splices_v1": (
        "Incremental edits",
        "Local edits travel as small bounded changes, not whole-document snapshots.",
    ),
    "typed_editor_intents_v1": (
        "Typed editor intents",
        "The editor accepts the shared typed intent vocabulary with the core's fail-closed and receipt behavior.",
    ),
    "lossless_tree_crdt_v1": (
        "Lossless cell tree",
        "The editor and the core exchange the document's lossless semantic cell tree.",
    ),
    "peer_replica_pull_v1": (
        "Self-repair on reconnect",
        "On startup and reconnect the editor asks which of its replicas are missing and rebuilds them, without a controller push.",
    ),
    "native_hot_reload_generation_v1": (
        "Native hot reload",
        "A new agent-doc native library loads in place after an upgrade, without restarting the editor.",
    ),
    "cross_editor_native_harness_v1": (
        "Cross-editor test harness",
        "The adapter's production sync path runs in the headless cross-editor conformance harness.",
    ),
    "controller_reboot_self_heal_v1": (
        "Controller restart recovery",
        "The editor recovers by itself when the controller is gone, for example after a reboot.",
    ),
    "ide_hosted_tmux_v1": (
        "IDE-hosted tmux",
        "The editor shows the project's tmux session in its own terminal.",
    ),
}

SUMMARY_CELLS = {"supported": "Yes", "conditional": "Host", "staged": "Not yet", "not_applicable": "N/A"}
DETAIL_CELLS = {
    "supported": "supported",
    "conditional": "conditional",
    "staged": "staged",
    "not_applicable": "not applicable",
}
SOURCE_NOTE = "generated from editors/plugin-parity.tsv by `python3 scripts/check_editor_parity.py --write`; do not edit"
DOC_BLOCKS = {
    "README.md": "editor-parity-summary",
    "editors/PARITY.md": "editor-parity-detail",
}


def feature_text_problems(capabilities: list[list[str]]) -> list[str]:
    """Features the docs cannot describe: a TSV row without FEATURE_TEXT, or FEATURE_TEXT for no row."""
    features = [row[0] for row in capabilities]
    problems = [f"{feature} has no FEATURE_TEXT entry in scripts/check_editor_parity.py" for feature in features if feature not in FEATURE_TEXT]
    problems += [f"FEATURE_TEXT names {feature}, which plugin-parity.tsv does not declare" for feature in FEATURE_TEXT if feature not in features]
    return problems


def table(header: list[str], body: list[list[str]]) -> list[str]:
    return [
        "| " + " | ".join(header) + " |",
        "|" + "|".join("---" for _ in header) + "|",
        *("| " + " | ".join(cells) + " |" for cells in body),
    ]


def render_summary(capabilities: list[list[str]]) -> str:
    header = ["Capability", *(name for _, name in EDITOR_COLUMNS)]
    body = [[FEATURE_TEXT[row[0]][0], *(SUMMARY_CELLS[cell] for cell in row[2:])] for row in capabilities]
    return "\n".join(
        [
            *table(header, body),
            "",
            "Yes: supported. Host: supported where the host platform allows it. "
            "Not yet: staged, never advertised early. N/A: does not fit how that editor is hosted. "
            "Details, requirements and what each capability means: "
            "[Editor parity](editors/PARITY.md#capability-matrix).",
        ]
    )


def render_detail(capabilities: list[list[str]]) -> str:
    header = ["Capability", "Core", *(name for _, name in EDITOR_COLUMNS), "What it means"]
    body = [
        [
            f"{FEATURE_TEXT[row[0]][0]} (`{row[0]}`)",
            row[1],
            *(DETAIL_CELLS[cell] for cell in row[2:]),
            FEATURE_TEXT[row[0]][1],
        ]
        for row in capabilities
    ]
    totals = []
    for index, (_, name) in enumerate(EDITOR_COLUMNS, 2):
        advertised = sum(row[index] in ADVERTISED_STATES for row in capabilities)
        totals.append(f"{name} {advertised}")
    return "\n".join(
        [
            *table(header, body),
            "",
            f"Capabilities advertised (supported or conditional) of {len(capabilities)}: " + ", ".join(totals) + ".",
        ]
    )


def render_block(name: str, body: str) -> str:
    return f"<!-- BEGIN {name} ({SOURCE_NOTE}) -->\n{body}\n<!-- END {name} -->"


def replace_block(text: str, name: str, body: str) -> str:
    """Return text with the generated block named `name` replaced by `body`."""
    begin = f"<!-- BEGIN {name} "
    end = f"<!-- END {name} -->"
    start = text.find(begin)
    finish = text.find(end)
    if start < 0 or finish < start or text.count(begin) != 1 or text.count(end) != 1:
        raise ValueError(f"expected exactly one {begin}...{end} block")
    return text[:start] + render_block(name, body) + text[finish + len(end) :]


def rendered_docs(root: Path, capabilities: list[list[str]]) -> dict[Path, str]:
    """Each generated doc's full text with its block regenerated from capabilities."""
    problems = feature_text_problems(capabilities)
    if problems:
        raise ValueError("; ".join(problems))
    bodies = {"editor-parity-summary": render_summary(capabilities), "editor-parity-detail": render_detail(capabilities)}
    result = {}
    for relative, name in DOC_BLOCKS.items():
        path = root / relative
        try:
            result[path] = replace_block(path.read_text(), name, bodies[name])
        except ValueError as error:
            raise ValueError(f"{relative}: {error}") from None
    return result


def stale_docs(root: Path) -> list[str]:
    capabilities = rows(root / "editors/plugin-parity.tsv", 8)
    return [
        f"{path.relative_to(root)} editor parity table is stale; run python3 scripts/check_editor_parity.py --write"
        for path, text in rendered_docs(root, capabilities).items()
        if path.read_text() != text
    ]


def write_docs(root: Path) -> str:
    capabilities = rows(root / "editors/plugin-parity.tsv", 8)
    changed = []
    for path, text in rendered_docs(root, capabilities).items():
        if path.read_text() != text:
            path.write_text(text)
            changed.append(str(path.relative_to(root)))
    return "Editor parity tables: " + (f"regenerated {', '.join(changed)}." if changed else "already current.")


def check_docs(root: Path) -> str:
    problems = stale_docs(root)
    if problems:
        raise ValueError("; ".join(problems))
    return "Editor parity tables: README.md and editors/PARITY.md match plugin-parity.tsv."


def self_test() -> str:
    def row(version: str, nvim: str, emacs: str = "Unchanged.", vim: str = "Unchanged.") -> list[str]:
        return [version, "change", "jb", "vscode", "zed", nvim, emacs, vim, "evidence"]

    assert bridge_client_problems([row("0.35.608", "Not shipped.", "Not shipped.", "Not shipped.")]) == []
    assert bridge_client_problems([row("0.35.609", "Unchanged.")]) == []
    problems = bridge_client_problems([row("0.35.609", "Not shipped.", vim="Not shipped")])
    assert len(problems) == 2 and "nvim" in problems[0] and "vim cell" in problems[1], problems
    assert bridge_client_problems([row("0.36.0", "not shipped.")]), "a later minor still ships the clients"
    assert version_key("0.35.10") < version_key("0.35.608") < version_key("0.35.609")

    def capability(requirement: str, jetbrains: str, nvim: str) -> list[str]:
        return ["feature_v1", requirement, jetbrains, "supported", "staged", nvim, "staged", "not_applicable"]

    assert capability_problems([capability("required", "conditional", "not_applicable")]) == []
    assert capability_problems([capability("optional", "staged", "supported")]) == []
    problems = capability_problems([capability("required", "not_applicable", "n/a")])
    assert len(problems) == 2 and "JetBrains" in problems[0] and "Neovim" in problems[1], problems

    # Generated tables: rendered from the TSV, refused when stale or undescribed.
    sample = [
        ["operator_text_authority_v1", "required", "supported", "supported", "staged", "supported", "supported", "supported"],
        ["ide_hosted_tmux_v1", "required", "conditional", "supported", "staged", "not_applicable", "staged", "not_applicable"],
    ]
    summary = render_summary(sample)
    assert "| IDE-hosted tmux | Host | Yes | Not yet | N/A | Not yet | N/A |" in summary, summary
    detail = render_detail(sample)
    assert "| IDE-hosted tmux (`ide_hosted_tmux_v1`) | required | conditional | supported | staged | not applicable |" in detail, detail
    assert "of 2: JetBrains 2, VS Code 2, Zed 0, Neovim 1, Emacs 1, Vim 1." in detail, detail
    assert feature_text_problems([["new_feature_v1", *sample[0][1:]]])[0].startswith("new_feature_v1 has no FEATURE_TEXT")
    try:
        replace_block("no markers", "editor-parity-summary", "x")
        raise AssertionError("a doc without its generated block must be refused")
    except ValueError:
        pass
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch)
        (root / "editors").mkdir()
        header = "# feature\tcore\tjetbrains\tvscode\tzed\tnvim\temacs\tvim\n"
        tsv = root / "editors/plugin-parity.tsv"
        listed = {row[0] for row in sample}
        full = sample + [[feature, "optional", *["staged"] * 6] for feature in FEATURE_TEXT if feature not in listed]
        tsv.write_text(header + "".join("\t".join(row) + "\n" for row in full))
        for relative, name in DOC_BLOCKS.items():
            (root / relative).write_text(f"intro\n\n<!-- BEGIN {name} (old) -->\nhand edit\n<!-- END {name} -->\n\noutro\n")
        assert len(stale_docs(root)) == 2, "hand-edited blocks must be stale"
        assert "regenerated README.md, editors/PARITY.md" in write_docs(root)
        assert stale_docs(root) == [] and write_docs(root).endswith("already current.")
        readme = (root / "README.md").read_text()
        assert readme.startswith("intro\n\n<!-- BEGIN editor-parity-summary (generated") and readme.endswith("-->\n\noutro\n"), readme
        full[0][4] = "supported"
        tsv.write_text(header + "".join("\t".join(row) + "\n" for row in full))
        assert len(stale_docs(root)) == 2, "a TSV change must make both tables stale"
        tsv.write_text(header + "".join("\t".join(row) + "\n" for row in full[1:]))
        try:
            stale_docs(root)
            raise AssertionError("FEATURE_TEXT for a feature the TSV dropped must be refused")
        except ValueError as error:
            assert "operator_text_authority_v1, which plugin-parity.tsv does not declare" in str(error), error
    return "Editor parity self-test passed."


def verify(root: Path) -> str:
    manifest = tomllib.loads((root / "Cargo.toml").read_text())
    version = manifest["package"]["version"]
    # version, change, jetbrains, vscode, zed, nvim, emacs, vim, evidence
    releases = rows(root / "editors/release-parity.tsv", 9)
    matching = [row for row in releases if row[0] == version]
    if len(matching) != 1:
        raise ValueError(f"release {version} requires exactly one editor parity audit row")
    problems = bridge_client_problems(releases)
    if problems:
        raise ValueError("; ".join(problems))
    problems = capability_problems(rows(root / "editors/plugin-parity.tsv", 8))
    problems += stale_docs(root)
    if problems:
        raise ValueError("; ".join(problems))
    return f"Editor parity audit: {version} covered; required JetBrains/VS Code capabilities declared; parity tables current."


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--self-test", action="store_true", help="check the audit rules against fixtures")
    mode.add_argument("--check-docs", action="store_true", help="only check the generated parity tables")
    mode.add_argument("--write", action="store_true", help="regenerate the parity tables from plugin-parity.tsv")
    args = parser.parse_args()
    try:
        if args.self_test:
            print(self_test())
        elif args.check_docs:
            print(check_docs(args.root))
        elif args.write:
            print(write_docs(args.root))
        else:
            print(verify(args.root))
    except (OSError, ValueError, KeyError) as error:
        parser.exit(1, f"editor parity audit failed: {error}\n")
