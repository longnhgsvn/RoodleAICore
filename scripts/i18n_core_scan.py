#!/usr/bin/env python3
"""Scan hardcoded Vietnamese strings in the Roodle Core LMS workspace.

The goal is to find user-facing messages written directly in Rust source
instead of using i18n keys via `roodle_core::i18n::tr(lang, "key")`.

Usage:
  scripts/i18n_core_scan.py scan [--out reports/i18n-core-scan.json] [--check]
  scripts/i18n_core_scan.py keys
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CORE_CRATES = [
    "roodle-core", "roodle-db", "roodle-identity", "roodle-course",
    "roodle-content", "roodle-assessment", "roodle-engagement",
    "roodle-reporting", "roodle-storage", "roodle-storage-s3", "roodle-jobs",
    "roodle-worker", "roodle-core-server", "roodle-route-identity",
    "roodle-route-course", "roodle-route-assessment", "roodle-route-engagement",
    "roodle-route-admin-min", "roodle-views-course", "roodle-views-assessment",
    "roodle-views-engagement",
]
VI_RE = re.compile(
    "[àáảãạăằắẳẵặâầấẩẫậèéẻẽẹêềếểễệìíỉĩịòóỏõọôồốổỗộơờớởỡợ"
    "ùúủũụưừứửữựỳýỷỹỵđÀÁẢÃẠĂẰẮẲẴẶÂẦẤẨẪẬÈÉẺẼẸÊỀẾỂỄỆÌÍỈĨỊÒÓỎÕỌ"
    "ÔỒỐỔỖỘƠỜỚỞỠỢÙÚỦŨỤƯỪỨỬỮỰỲÝỶỸỴĐ]"
)
STR_RE = re.compile(r'"((?:[^"\\]|\\.)*)"')
LOCALE_DIR = ROOT / "crates" / "roodle-core" / "locales"


def scan_core() -> list[dict]:
    findings = []
    for crate in CORE_CRATES:
        base = ROOT / "crates" / crate / "src"
        if not base.exists():
            continue
        for path in sorted(base.rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            for lineno, line in enumerate(path.read_text(encoding="utf-8", errors="ignore").splitlines(), 1):
                code = line.split("//", 1)[0]
                for match in STR_RE.finditer(code):
                    text = match.group(1)
                    if VI_RE.search(text):
                        findings.append({"file": rel, "line": lineno, "text": text[:240]})
    return findings


def check_locale_keys() -> tuple[set[str], set[str]]:
    en = json.loads((LOCALE_DIR / "core_en.json").read_text(encoding="utf-8"))
    vi = json.loads((LOCALE_DIR / "core_vi.json").read_text(encoding="utf-8"))
    return set(en), set(vi)


def main() -> int:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd", required=True)
    scan_p = sub.add_parser("scan")
    scan_p.add_argument("--out", default="reports/i18n-core-scan.json")
    scan_p.add_argument("--check", action="store_true")
    sub.add_parser("keys")
    args = parser.parse_args()

    if args.cmd == "keys":
        en, vi = check_locale_keys()
        print(f"en_keys={len(en)} vi_keys={len(vi)} missing_vi={sorted(en - vi)} extra_vi={sorted(vi - en)}")
        return 0 if en == vi else 1

    findings = scan_core()
    out = ROOT / args.out
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"count": len(findings), "findings": findings}, ensure_ascii=False, indent=2), encoding="utf-8")
    by_file: dict[str, int] = {}
    for item in findings:
        by_file[item["file"]] = by_file.get(item["file"], 0) + 1
    print(f"hardcoded_vietnamese_strings={len(findings)} files={len(by_file)} report={out}")
    for file, count in sorted(by_file.items(), key=lambda kv: (-kv[1], kv[0]))[:15]:
        print(f"  {count:4} {file}")
    return 1 if args.check and findings else 0


if __name__ == "__main__":
    sys.exit(main())
