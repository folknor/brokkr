"""Run random build sequences, or replay a printed seed with --seed N."""

import argparse
import os
import secrets
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--seed", type=int)
parser.add_argument("--count", type=int, default=100)
args = parser.parse_args()
for _ in range(1 if args.seed is not None else args.count):
    seed = args.seed if args.seed is not None else secrets.randbits(32)
    print(f"build sequence seed {seed}", flush=True)
    subprocess.run(
        ["brokkr", "test", "--timeout", "120", "build_sequence_generated"],
        env=dict(os.environ, BUILD_SEQUENCE_SEED=str(seed)),
        check=True,
    )
