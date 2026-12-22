"""Exercise the production lint against real Cargo targets without any dependencies."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("production_clippy.py")
FLOAT = "pub fn rate(value: f64) -> f64 { value / 2.0 }\n"


class ProductionClippyTest(unittest.TestCase):
    def test_only_production_libraries_and_binaries_reject_floats(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def write(path, contents):
                file = root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(contents)

            def lint():
                return subprocess.run([sys.executable, SCRIPT], cwd=root, capture_output=True, text=True)

            write("rust-toolchain.toml", (SCRIPT.parents[2] / "rust-toolchain.toml").read_text())
            write("Cargo.toml", """
[workspace]
members = ["test-utils"]
[package]
name = "node"
version = "0.1.0"
edition = "2024"
""")
            write("test-utils/Cargo.toml", '[package]\nname = "starknet-pq-test-utils"\nversion = "0.1.0"\nedition = "2024"\n')
            write("test-utils/src/lib.rs", FLOAT)
            write("src/lib.rs", "#[cfg(test)]\n" + FLOAT)
            write("src/main.rs", "fn main() {}")
            write("tests/flow.rs", FLOAT)
            write("benches/speed.rs", FLOAT)
            write("examples/cost.rs", FLOAT + "fn main() {}")
            subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, check=True)
            clean = lint()
            self.assertEqual(clean.returncode, 0, clean.stderr)

            write("src/lib.rs", FLOAT)
            library = lint()
            self.assertNotEqual(library.returncode, 0)
            self.assertIn("disallowed type `f64`", library.stderr)
            self.assertIn("floating-point arithmetic detected", library.stderr)

            write("src/lib.rs", "")
            write("src/main.rs", """
fn main() {
    let seconds = std::time::Duration::ZERO.as_secs_f64();
    println!("{} {}", seconds.recip(), 0.25f32.sin().round());
    println!("{} {}", seconds.midpoint(1.0), 0.25f32.midpoint(0.75));
}
""")
            binary = lint()
            self.assertNotEqual(binary.returncode, 0)
            self.assertIn("disallowed method `std::time::Duration::as_secs_f64`", binary.stderr)
            self.assertIn("disallowed method `f64::recip`", binary.stderr)
            self.assertIn("disallowed method `f32::sin`", binary.stderr)
            self.assertIn("disallowed method `f32::round`", binary.stderr)
            self.assertIn("disallowed method `f64::midpoint`", binary.stderr)
            self.assertIn("disallowed method `f32::midpoint`", binary.stderr)
