#!/usr/bin/env python3
"""Fail release verification on missing editor coverage or required capability drift."""

import argparse
from pathlib import Path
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
    if problems:
        raise ValueError("; ".join(problems))
    return f"Editor parity audit: {version} covered; required JetBrains/VS Code capabilities declared."


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--self-test", action="store_true", help="check the audit rules against fixtures")
    args = parser.parse_args()
    try:
        print(self_test() if args.self_test else verify(args.root))
    except (OSError, ValueError, KeyError) as error:
        parser.exit(1, f"editor parity audit failed: {error}\n")
