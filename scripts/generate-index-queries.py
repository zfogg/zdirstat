#!/usr/bin/env python3
"""Run sqlc-gen-rust, then retain native SQLite binds and attach query metadata."""

import argparse
import re
import subprocess
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
CONFIG = ROOT / "sqlc.yaml"
OUTPUT = ROOT / "src/index/generated.rs"

# Skip SQL string literals, quoted identifiers, and comments when finding bind names.
SQL_TOKEN = re.compile(
    r"""--[^\n]*|/\*[\s\S]*?\*/|'(?:''|[^'])*'|"(?:""|[^"])*"|"""
    r"""`(?:``|[^`])*`|\[[^\]]*\]|(?P<bind>:[a-z][a-z0-9_]*)|(?P<positional>\?\d*)"""
)
HEADER = re.compile(r"^-- name: (\w+) :(one|many|exec)\s*$", re.M)
QUERY_IMPL = re.compile(
    r"impl(?:<'a>)? (\w+)(?:<'a>)? \{\n"
    r"    pub const QUERY:.*?\n}\n"
    r"impl(?:<'a>)? \1(?:<'a>)? \{\n"
    r".*?\n}\n",
    re.S,
)


def adapt(source, generated):
    parts = HEADER.split(source)
    declarations = {
        name: (kind, sql.strip().removesuffix(";"))
        for name, kind, sql in zip(parts[1::3], parts[2::3], parts[3::3])
    }
    seen = set()

    def query_impl(match):
        name = match[1]
        kind, sql = declarations[name]
        seen.add(name)
        fields = re.search(
            rf"^pub struct {name}(?:<'a>)? \{{\n(.*?)^}}", generated, re.M | re.S
        )
        fields = re.findall(r"^    (\w+):", fields[1], re.M) if fields else []
        tokens = list(SQL_TOKEN.finditer(sql))
        bindings = {token["bind"][1:] for token in tokens if token["bind"]}
        if any(token["positional"] for token in tokens) or bindings != set(fields):
            raise SystemExit(f"{name}: SQL bind names differ from generated fields")
        pairs = ",\n            ".join(
            f'(":{field}", &self.{field})' for field in fields
        )
        hashes = "#"
        while f'"{hashes}' in sql:
            hashes += "#"
        if kind == "exec":
            query_trait, row = "WriteQuery", ""
        else:
            query_trait = "ReadQuery"
            row = (
                f"\n    type Row = {name}Row;\n\n"
                f"    const DECODE: fn(&rusqlite::Row<'_>) -> rusqlite::Result<Self::Row> = "
                f"{name}Row::from_row;\n"
            )
        declaration = f"{name}<'_>" if f"pub struct {name}<'a>" in generated else name
        return (
            f"impl TypedQuery for {declaration} {{\n"
            f'    const NAME: &\'static str = "{name}";\n'
            f'    const SQL: &\'static str = r{hashes}"{sql}"{hashes};\n\n'
            "    fn params(&self) -> impl AsRef<[(&str, &dyn rusqlite::ToSql)]> {\n"
            f"        let params: [(&str, &dyn rusqlite::ToSql); {len(fields)}] = [\n"
            f"            {pairs}\n"
            "        ];\n"
            "        params\n"
            "    }\n}\n"
            f"impl {query_trait} for {declaration} {{{row}}}\n"
        )

    generated = re.sub(
        r"pub trait RusqliteClient \{.*?\n}\nimpl .*?\n}\nimpl .*?\n}\n",
        "use super::queries::{ReadQuery, TypedQuery, WriteQuery};\n",
        generated,
        count=1,
        flags=re.S,
    )
    generated = QUERY_IMPL.sub(query_impl, generated)
    generated = re.sub(
        r"impl (\w+) \{\n    pub const fn builder\(\) -> \1Builder<'static, \(\)>"
        r".*?impl<'a> \1Builder<'a, \(\)> \{.*?\n}\n",
        "",
        generated,
        flags=re.S,
    )
    if seen != declarations.keys():
        raise SystemExit(f"Missing generated queries: {declarations.keys() - seen}")
    return generated


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="zdirstat-sqlc-") as directory:
        work = Path(directory)
        (work / "sql").mkdir(parents=True)
        for path in (ROOT / "sql").glob("*.sql"):
            (work / "sql" / path.name).write_bytes(path.read_bytes())
        (work / "sqlc.yaml").write_bytes(CONFIG.read_bytes())
        subprocess.run(["sqlc", "generate"], cwd=work, check=True)
        output = work / ".sqlc/generated.rs"
        source = (work / "sql/queries.sql").read_text(encoding="utf-8")
        generated = adapt(source, output.read_text(encoding="utf-8"))
        output.write_text(generated, encoding="utf-8")
        subprocess.run(
            ["rustfmt", "--edition", "2024", str(output)], cwd=ROOT, check=True
        )
        generated = output.read_text(encoding="utf-8")
        if args.check:
            if OUTPUT.read_text(encoding="utf-8") != generated:
                raise SystemExit(
                    "Run python scripts/generate-index-queries.py to regenerate queries"
                )
        else:
            OUTPUT.write_text(generated, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
