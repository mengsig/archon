"""Offline checks for email redaction of bench output."""

import unittest

import redact

PERSONAL = b'someone@' + b'example-mail.test'


class RedactTests(unittest.TestCase):
    def test_personal_address_is_replaced_anywhere(self):
        data = b'{"answer": "mail ' + PERSONAL + b'", "other": "<' + PERSONAL.upper() + b'>"}'
        self.assertEqual(redact.redact_bytes(data),
                         b'{"answer": "mail [redacted-email]", "other": "<[redacted-email]>"}')

    def test_noreply_and_fixture_addresses_are_kept(self):
        kept = b'noreply@anthropic.com 1+a@users.noreply.github.com x@example.com archon@openai.com'
        self.assertEqual(redact.redact_bytes(kept), kept)

    def test_personal_address_at_a_vendor_domain_is_replaced(self):
        address = b'someone@' + b'anthropic.com'
        self.assertEqual(redact.redact_bytes(address), redact.PLACEHOLDER)

    def test_ssh_git_url_is_kept_next_to_a_personal_address(self):
        url = b'git@github.com:org/repo.git'
        data = url + b' and ' + PERSONAL + b' and git@host.example.test:a/b'
        self.assertEqual(redact.redact_bytes(data),
                         url + b' and [redacted-email] and git@host.example.test:a/b')
        self.assertEqual(redact.personal_addresses(data), [PERSONAL])

    def test_address_before_a_colon_and_space_is_still_redacted(self):
        self.assertEqual(redact.redact_bytes(PERSONAL + b': hello'), b'[redacted-email]: hello')

    def test_leading_punctuation_and_trailing_digits_are_redacted(self):
        self.assertEqual(redact.redact_bytes(b'_' + PERSONAL), b'[redacted-email]')
        self.assertEqual(redact.redact_bytes(b'+' + PERSONAL + b'1'), b'[redacted-email]')

    def test_fixture_address_before_sentence_punctuation_is_kept(self):
        text = b'mail p@example.com. then q@example.org, and r@example.net;'
        self.assertEqual(redact.redact_bytes(text), text)

    def test_utf16_text_is_detected_in_binary_data(self):
        data = b'\x00\x01' + PERSONAL.decode().encode('utf-16le') + b'\x00'
        self.assertEqual(redact.personal_addresses(data), [])
        self.assertEqual(redact.personal_addresses_any_encoding(data), [PERSONAL])

    def test_text_without_address_is_unchanged(self):
        self.assertEqual(redact.redact_bytes(b'user@ and @handle'), b'user@ and @handle')


if __name__ == '__main__':
    unittest.main()
