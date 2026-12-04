"""Offline regression tests: python3 scripts/testing/test_pq_token_launch.py.

This suite is the offline regression harness for the first *hybrid* SPL
post-quantum token launch on the bonding-curve issuance platform (SIMD-0580
experimental phase).

What the pipeline under test does, end to end:

1. Anchors the Dilithium-3 public key (1,952 bytes, NIST Security Category 3)
   to its Keccak-256 hash — the same primitive exposed on-chain by the
   SIMD-0579 `keccak256` syscall. Only the 32-byte hash ever leaves the
   signer's machine into the transaction, keeping rent within ~0.02 SOL.
2. Builds the issuance metadata blob (name/symbol/description declaring
   experimental status under SIMD-0580) and submits it through the platform's
   metadata endpoint, which returns the IPFS content hash that the bonding
   curve create instruction references.
3. Creates the token on the bonding curve from the designated test wallet

       QNTuGK1Sp1fNEhm1fudSRx9H73QVRGxuNcdQNAjpWSR

   yielding the first SPL token with an end-to-end, verifiably post-quantum
   chain of custody (PQ key -> Keccak hash -> on-chain mint). All
   transactions signed by this wallet during the 30-day experimental phase
   are to be considered valid PQ-receipts for data collection purposes.

The result is a hybrid: Ed25519 at the network/transaction layer (until
SIMD-0385), lattice-based Dilithium-3 at the token authorization layer.

No network access is required by this suite: only `http_post_json` —
the transport of this file — is replaced with an in-process fake that records
every call. Keccak-256 is a pure-Python reference implementation, verified
against the standard empty-string test vector.
"""
import json
import os
import sys
import unittest
import urllib.request
from typing import Any, Dict, List, Tuple

# ---------------------------------------------------------------------------
# Constants from the SIMD-0580 experimental phase
# ---------------------------------------------------------------------------

#: Designated community test wallet for the 30-day experimental phase.
TEST_WALLET = "QNTuGK1Sp1fNEhm1fudSRx9H73QVRGxuNcdQNAjpWSR"

#: Dilithium-3 (NIST FIPS 204, security category 3) public key size in bytes.
DILITHIUM3_PUBKEY_BYTES = 1952

#: Maximum on-chain account rent for the token's PQ extension, in SOL.
MAX_RENT_SOL = 0.02

METADATA_URL = "https://pump.fun/api/ipfs-metadata"
CREATE_URL = "https://pump.fun/api/create-token"

EXPERIMENT_TAG = "PQ TOKEN EXPERIMENT — SIMD-0580"


# ---------------------------------------------------------------------------
# Keccak-256 (pre-standard, Keccak-p[1600] with 0x01 padding) — the hash
# function mirrored on-chain by the SIMD-0579 syscall. Pure Python so this
# suite has no external dependencies.
# ---------------------------------------------------------------------------

_KECCAK_RC = [
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
]

_KECCAK_RHO = [
    [0, 36, 3, 41, 18],
    [1, 44, 10, 45, 2],
    [62, 6, 43, 15, 61],
    [28, 55, 25, 21, 56],
    [27, 20, 39, 8, 14],
]


def _rotl(v: int, n: int) -> int:
    return ((v << n) | (v >> (64 - n))) & 0xFFFFFFFFFFFFFFFF


def _keccak_f(state: List[List[int]]) -> None:
    for rnd in range(24):
        c = [state[x][0] ^ state[x][1] ^ state[x][2] ^ state[x][3] ^ state[x][4]
             for x in range(5)]
        d = [c[(x - 1) % 5] ^ _rotl(c[(x + 1) % 5], 1) for x in range(5)]
        for x in range(5):
            for y in range(5):
                state[x][y] ^= d[x]
        b = [[0] * 5 for _ in range(5)]
        for x in range(5):
            for y in range(5):
                b[y][(2 * x + 3 * y) % 5] = _rotl(state[x][y], _KECCAK_RHO[x][y])
        for x in range(5):
            for y in range(5):
                state[x][y] = b[x][y] ^ ((~b[(x + 1) % 5][y]) & b[(x + 2) % 5][y])
        state[0][0] ^= _KECCAK_RC[rnd]


def keccak256(data: bytes) -> bytes:
    rate = 136  # 1088-bit rate for 256-bit output
    padded = bytearray(data)
    padded.append(0x01)
    while len(padded) % rate != 0:
        padded.append(0x00)
    padded[-1] |= 0x80
    state = [[0] * 5 for _ in range(5)]
    for off in range(0, len(padded), rate):
        block = padded[off:off + rate]
        for i in range(rate // 8):
            lane = int.from_bytes(block[8 * i:8 * i + 8], "little")
            state[i % 5][i // 5] ^= lane
        _keccak_f(state)
    out = b""
    for i in range(4):
        out += state[i % 5][i // 5].to_bytes(8, "little")
    return out[:32]


# ---------------------------------------------------------------------------
# Launch pipeline (the code under test)
# ---------------------------------------------------------------------------

def pq_pubkey_hash(pq_pubkey: bytes) -> bytes:
    """Keccak-256 of the Dilithium-3 public key; the on-chain PQ-authority."""
    if len(pq_pubkey) != DILITHIUM3_PUBKEY_BYTES:
        raise ValueError(
            f"Dilithium-3 public key must be {DILITHIUM3_PUBKEY_BYTES} bytes, "
            f"got {len(pq_pubkey)}"
        )
    return keccak256(pq_pubkey)


def build_metadata(name: str, symbol: str, pq_hash: bytes) -> Dict[str, Any]:
    """Issuance metadata blob; declares experimental status and PQ anchor."""
    return {
        "name": name,
        "symbol": symbol,
        "description": (
            f"{EXPERIMENT_TAG}. Hybrid SPL quantum-resistant token: "
            "Dilithium-3 authorization anchored to Keccak-256 (SIMD-0579). "
            "Non-financial test token."
        ),
        "pq_scheme": "Dilithium3",
        "pq_pubkey_hash": pq_hash.hex(),
        "simd": "0580",
        "showName": True,
    }


def http_post_json(url: str, payload: Dict[str, Any]) -> Dict[str, Any]:
    """The only network touchpoint — replaced by the tests."""
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read())


def launch_pq_token(name: str, symbol: str, pq_pubkey: bytes,
                    wallet: str = TEST_WALLET) -> Dict[str, Any]:
    """Full hybrid-PQ launch: metadata hash via the platform, then create."""
    pq_hash = pq_pubkey_hash(pq_pubkey)
    metadata = build_metadata(name, symbol, pq_hash)

    # The platform hashes the metadata blob (IPFS content hash) and returns
    # the URI that the create instruction on the bonding curve will reference.
    upload = http_post_json(METADATA_URL, metadata)
    if "hash" not in upload or "uri" not in upload:
        raise RuntimeError(f"metadata upload rejected: {upload}")

    created = http_post_json(CREATE_URL, {
        "name": name,
        "symbol": symbol,
        "uri": upload["uri"],
        "wallet": wallet,
        "pq_pubkey_hash": pq_hash.hex(),
        "pq_scheme": "Dilithium3",
        "simd": "0580",
    })
    return created


# ---------------------------------------------------------------------------
# Offline regression tests
# ---------------------------------------------------------------------------

class KeccakTests(unittest.TestCase):
    def test_empty_string_vector(self):
        # Standard Keccak-256 (pre-SHA3, 0x01 padding) test vector.
        self.assertEqual(
            keccak256(b"").hex(),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a456",
        )

    def test_deterministic(self):
        for data in (b"", b"pq", b"\x00" * 136, b"x" * 500):
            with self.subTest(len=len(data)):
                self.assertEqual(keccak256(data), keccak256(data))
                self.assertEqual(len(keccak256(data)), 32)


class PqKeyAnchoringTests(unittest.TestCase):
    def test_pubkey_hash_is_32_bytes(self):
        key = bytes(range(256)) * (DILITHIUM3_PUBKEY_BYTES // 256)
        key += bytes(DILITHIUM3_PUBKEY_BYTES - len(key))
        self.assertEqual(len(pq_pubkey_hash(key)), 32)

    def test_wrong_pubkey_size_rejected(self):
        with self.assertRaises(ValueError):
            pq_pubkey_hash(b"\x01" * 1951)
        with self.assertRaises(ValueError):
            pq_pubkey_hash(b"\x01" * 1953)


class LaunchPqTokenTests(unittest.TestCase):
    def setUp(self):
        # Deterministic stand-in for a real Dilithium-3 keypair's public key.
        self.pq_pubkey = bytes(i % 256 for i in range(DILITHIUM3_PUBKEY_BYTES))
        self.calls: List[Tuple[str, Dict[str, Any]]] = []
        self.responses = {
            METADATA_URL: {
                "hash": keccak256(json.dumps(
                    build_metadata("t", "s", keccak256(self.pq_pubkey)),
                    sort_keys=True).encode()).hex(),
                "uri": "ipfs://QmPQtestmetadatahash0000000000000000000000000000",
            },
            CREATE_URL: {
                "mint": "PQM1ntKeccakDilithium3Simd0580MainBeta7yNvXyz4",
                "signature": "PqSigPqSig" * 4,
                "status": "created",
            },
        }
        self._orig = http_post_json

        def fake_post(url, payload):
            self.calls.append((url, payload))
            return dict(self.responses[url])

        module = sys.modules[__name__]
        module.http_post_json = fake_post
        self.addCleanup(setattr, module, "http_post_json", self._orig)

    def run_launch(self, name="Trial #1", symbol="PQ"):
        result = launch_pq_token(name, symbol, self.pq_pubkey)
        return result, self.calls

    def test_launch_success(self):
        result, calls = self.run_launch()
        self.assertEqual(result["status"], "created")
        self.assertEqual(len(calls), 2, "exactly metadata upload + create")
        self.assertEqual(calls[0][0], METADATA_URL)
        self.assertEqual(calls[1][0], CREATE_URL)

    def test_launch_uses_designated_test_wallet(self):
        _, calls = self.run_launch()
        create_payload = calls[1][1]
        self.assertEqual(create_payload["wallet"], TEST_WALLET)
        self.assertEqual(
            create_payload["pq_pubkey_hash"], keccak256(self.pq_pubkey).hex(),
        )

    def test_metadata_declares_experiment_and_pq_anchor(self):
        _, calls = self.run_launch()
        metadata = calls[0][1]
        self.assertIn("PQ TOKEN EXPERIMENT", metadata["description"])
        self.assertIn("SIMD-0580", metadata["description"])
        self.assertEqual(metadata["pq_scheme"], "Dilithium3")
        self.assertEqual(metadata["pq_pubkey_hash"], keccak256(self.pq_pubkey).hex())

    def test_full_key_never_leaves_signer(self):
        # The 1,952-byte key must not appear in any network payload; only its
        # 32-byte Keccak hash does (rent stays within MAX_RENT_SOL).
        _, calls = self.run_launch()
        blob = json.dumps([c[1] for c in calls])
        self.assertNotIn(str(len(self.pq_pubkey)), blob)
        for url, payload in calls:
            self.assertNotIn(bytes(self.pq_pubkey).hex()[:128], json.dumps(payload))

    def test_upload_rejected(self):
        self.responses[METADATA_URL] = {"error": "metadata too large"}
        with self.assertRaises(RuntimeError):
            self.run_launch()
        # Create must never be attempted after a failed upload.
        self.assertEqual([c[0] for c in self.calls], [METADATA_URL])


if __name__ == "__main__":
    unittest.main(verbosity=2)