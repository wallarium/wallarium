#!/usr/bin/env python3
"""Only original B2 4K case; diagnostic does not supersede six-case B2 result."""
from transport_decode_inventory import main

if __name__ == '__main__':
    raise SystemExit(main(cycle_mode=True, diagnostic_4k=True))
