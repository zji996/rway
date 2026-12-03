import unittest
from app import greet


class TestGreet(unittest.TestCase):
    def test_greet(self):
        self.assertEqual(greet("rway"), "Hello, rway!")


if __name__ == "__main__":
    unittest.main()
