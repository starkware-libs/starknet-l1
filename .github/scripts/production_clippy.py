"""Extra Clippy pass for production Rust. Run from the root, prover, seeder or signer workspace."""

import json
import os
import subprocess
import tempfile
from pathlib import Path


def production_packages():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]
    ))
    return [
        package["name"] for package in metadata["packages"]
        if package["name"] != "starknet-pq-test-utils"
    ]


def production_config():
    # Extend the shared settings so existing #[expect] attributes still see their lints.
    root = Path(__file__).resolve().parents[2]
    config = (root / "clippy.toml").read_text()
    types = "disallowed-types = ["
    if config.count(types) != 1:
        raise SystemExit("Expected one disallowed-types list in clippy.toml")
    config = config.replace(types, types + '\n    "f16", "f32", "f64", "f128",')
    # Clippy's `float_arithmetic` checks operators. The method list covers inferred float types.
    methods = []
    for width in ("f32", "f64"):
        for method in ("as_secs", "from_secs", "try_from_secs", "mul", "div", "div_duration"):
            methods.append(f"std::time::Duration::{method}_{width}")
        for method in (
            "floor", "ceil", "round", "round_ties_even", "trunc", "fract", "abs",
            "recip", "midpoint", "mul_add", "div_euclid", "rem_euclid", "sqrt", "cbrt", "hypot",
            "powi", "powf", "exp", "exp2", "exp_m1", "ln", "ln_1p", "log", "log2", "log10",
            "to_degrees", "to_radians", "sin", "cos", "tan", "asin", "acos", "atan",
            "atan2", "sin_cos", "sinh", "cosh", "tanh", "asinh", "acosh", "atanh",
        ):
            methods.append(f"{width}::{method}")
    return config + f"\ndisallowed-methods = {json.dumps(methods)}\n"


def main():
    packages = production_packages()
    if not packages:
        raise SystemExit("No production packages found")
    with tempfile.TemporaryDirectory() as directory:
        (Path(directory) / "clippy.toml").write_text(production_config())
        result = subprocess.run(
            ["cargo", "clippy", "--locked", "--no-deps", "--lib", "--bins",
             *(f"--package={name}" for name in packages),
             "--", "-D", "warnings", "-F", "clippy::float_arithmetic"],
            env={**os.environ, "CLIPPY_CONF_DIR": directory},
        )
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
