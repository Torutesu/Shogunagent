import unittest
from unittest.mock import Mock, patch

from context_watch import route


class WatchTest(unittest.TestCase):
    @patch("context_watch.policy_call")
    def test_unlisted_and_revoked_never_forwarded(self, policy):
        allowed = {"local.app"}
        save = Mock()
        message = {"op": "snapshot", "bundle": "local.other"}
        self.assertFalse(route(message, allowed, None, save))
        policy.assert_not_called()
        route({"op": "forget", "bundle": "local.app"}, allowed, None, save)
        message["bundle"] = "local.app"
        self.assertFalse(route(message, allowed, None, save))
        policy.assert_called_once()
        save.assert_not_called()

    @patch("context_watch.policy_call")
    def test_only_filtered_change_reaches_store(self, policy):
        save = Mock()
        allowed = {"local.app"}
        message = {"op": "snapshot", "bundle": "local.app", "text": "raw"}
        policy.side_effect = [{"kind": "addition", "text": "filtered"}, None]
        self.assertTrue(route(message, allowed, None, save))
        self.assertFalse(route(message, allowed, None, save))
        save.assert_called_once_with("Untrusted AX addition from local.app:\nfiltered")
