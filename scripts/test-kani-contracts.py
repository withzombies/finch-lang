#!/usr/bin/env python3
"""The name of a successful proof alone is insufficient for a contract."""

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_contracts import CALLER_CHECKS, DIRECT, REQUIRED, audit, check_crate


def metadata(package):
    return dict(
        crate_name=package.replace("-", "_"),
        contracted_functions=[dict(function=f) for f in CALLER_CHECKS.get(package, ())],
        proof_harnesses=[
            dict(pretty_name=proof, contract=dict(contracted_function_name="symbol"),
                 attributes=dict(kind={"ProofForContract": {"target_fn": target}}))
            for proof, target in DIRECT[package].items()
        ],
    )


class ContractChecks(unittest.TestCase):
    def test_workspace_and_batches(self):
        crates = Path(__file__).resolve().parents[1] / "crates"
        self.assertEqual({p.parent.name for p in crates.glob("finch*/Cargo.toml")}, DIRECT.keys())
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            out = work / "target/host/debug"
            out.mkdir(parents=True)
            with (work / "checked.tsv").open("w") as receipt:
                for package, proofs in DIRECT.items():
                    batch = "runtime" if package == "finch-rt" else package
                    (out / f"{package}.kani-metadata.json").write_text(json.dumps(metadata(package)))
                    for proof in proofs:
                        print(batch, proof, sep="\t", file=receipt)
            full = audit(work, "all")
            self.assertEqual(full[0], len(DIRECT))
            split = zip(audit(work, "runtime"), audit(work, "compiler"))
            self.assertEqual(tuple(sum(pair) for pair in split), full)
            (out / "finchc.kani-metadata.json").unlink()
            with self.assertRaisesRegex(ValueError, "finchc contract proofs differ"):
                audit(work, "compiler")

    def test_reject_an_ordinary_proof_or_other_target(self):
        package = "finch-abi"
        for kind in ("Proof", {"ProofForContract": {"target_fn": "other"}}):
            data = metadata(package)
            data["proof_harnesses"][0]["attributes"]["kind"] = kind
            with self.assertRaisesRegex(ValueError, "contract proofs differ"):
                check_crate(package, DIRECT[package], [data])
        data = metadata(package)
        data["proof_harnesses"][0]["contract"] = None
        with self.assertRaisesRegex(ValueError, "no compiled contract"):
            check_crate(package, DIRECT[package], [data])

    def test_reject_missing_result_or_witness_requirement(self):
        package = "finch-rt"
        data = metadata(package)
        with self.assertRaisesRegex(ValueError, "solver result"):
            check_crate(package, set(), [data])
        with patch.dict(REQUIRED, runtime={}):
            with self.assertRaisesRegex(ValueError, "required cover"):
                check_crate(package, DIRECT[package], [data])

    def test_reject_missing_caller_contract_even_if_every_direct_proof_ran(self):
        package = "finch-rt"
        data = metadata(package)
        data["contracted_functions"].pop()
        with self.assertRaisesRegex(ValueError, "missing caller checks"):
            check_crate(package, DIRECT[package], [data, metadata("finch-abi")])


if __name__ == "__main__":
    unittest.main()
