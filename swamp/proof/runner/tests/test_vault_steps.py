"""The Vault fixture's steps (steps.py `vault_credentials`, `vault_facts`): the account's secrets never reach the api evidence or a
receipt, and the cases file can use every name `vault_credentials` binds."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import spec  # noqa: E402
import steps  # noqa: E402


class VaultSecrets(unittest.TestCase):
    def test_request_evidence_redacts_both_secrets_at_any_depth(self):
        request = {'body': {'url': 'https://vault.orbit', 'client_secret': 'secret', 'master_password': 'password'},
                   'mcp': {'params': {'arguments': [{'client_secret': 'secret'}]}}}
        kept = steps.redacted(request)
        self.assertEqual(kept['body'], {'url': 'https://vault.orbit', 'client_secret': '[REDACTED]', 'master_password': '[REDACTED]'})
        self.assertEqual(kept['mcp']['params']['arguments'], [{'client_secret': '[REDACTED]'}])
        self.assertEqual(request['body']['client_secret'], 'secret')

    def test_receipt_names_redact_the_bound_secrets_only(self):
        names = {'vault_client_secret': 'secret', 'vault_master_password': 'password', 'vault_url': 'https://vault.orbit', 'op': 7}
        self.assertEqual(steps.redacted_names(names), {'vault_client_secret': '[REDACTED]', 'vault_master_password': '[REDACTED]',
                                                       'vault_url': 'https://vault.orbit', 'op': 7})

    def test_the_setup_cases_load_with_the_bound_names(self):
        proof = Path(__file__).resolve().parents[2]
        loaded = spec.load(proof / 'vault/setup.cases.yaml', proof / 'batches.yaml')
        self.assertEqual(len(loaded.cases), 9)
        self.assertTrue(set(spec.VAULT_NAMES) <= spec.bound_names([spec.Step('vault_credentials', {})], ()))


if __name__ == '__main__':
    unittest.main()
