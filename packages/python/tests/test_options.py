import unittest

from hacienda.options import AccelerationConfig


class AccelerationConfigTests(unittest.TestCase):
    def test_defaults_to_automatic_acceleration(self):
        self.assertEqual(AccelerationConfig().provider, "auto")


if __name__ == "__main__":
    unittest.main()
