import sys

# Never write .pyc files into the fixture. Python validates a .pyc by source mtime (whole
# seconds) and size, so when an overlay swaps in a same-sized file within the same second
# (`break/` then `fix/`), a stale .pyc would still be imported and the old behavior would run.
sys.dont_write_bytecode = True
