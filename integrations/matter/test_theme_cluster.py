"""Test the server's actual SDK registry, JSON conversion and TLV encoding."""

import base64
import unittest

import theme_cluster
from chip.clusters.ClusterObjects import ALL_ATTRIBUTES
from matter_server.common.helpers.util import parse_value


class ThemeClusterTest(unittest.TestCase):
    def test_octet_string_write(self):
        request = b"\x01\x01\x00\x00\x00\x00\x00\x01{}"
        descriptor = ALL_ATTRIBUTES[theme_cluster.CLUSTER_ID][1]
        value = parse_value(
            "value",
            base64.b64encode(request).decode(),
            descriptor.attribute_type.Type,
            allow_none=False,
            allow_sdk_types=True,
        )
        self.assertEqual(value, request)
        self.assertEqual(descriptor.FromTLV(descriptor.ToTLV(None, value)), request)

    def test_read_descriptors(self):
        descriptors = ALL_ATTRIBUTES[theme_cluster.CLUSTER_ID]
        for attribute, value in ((0, 1), (2, b"\x01\x01\x00\x00\x00\x02\x00")):
            descriptor = descriptors[attribute]
            self.assertEqual(descriptor.FromTLV(descriptor.ToTLV(None, value)), value)


if __name__ == "__main__":
    unittest.main()
