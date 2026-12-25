"""Older upgrade scripts test a new version with `import app.main`: fetch the program and let it say its version."""
import subprocess

import main

subprocess.run([main.program(), "--version"], check=True, timeout=30, stdout=subprocess.DEVNULL)
