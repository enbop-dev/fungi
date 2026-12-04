"""Drive the shipped line terminal using a local pseudo-terminal."""
import os
from pathlib import Path
import pty
import re
import select
import signal
import subprocess
import sys
import time


def exercise_terminal(base, token_file):
    def launch(extra):
        master, slave = pty.openpty()
        try:
            proc = subprocess.Popen([sys.executable, str(Path(__file__).with_name("client.py")),
                base, token_file, "term", *extra], stdin=slave, stdout=slave, stderr=slave)
        except BaseException:
            os.close(master)
            raise
        finally:
            os.close(slave)
        return master, proc

    def close(master, proc):
        try:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=5)
        finally:
            os.close(master)

    def wait(master, pattern):
        output = bytearray()
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            if select.select([master], [], [], .2)[0]:
                output.extend(os.read(master, 8192))
                found = re.search(pattern,output)
                if found:
                    return found
        raise AssertionError((pattern, bytes(output)))

    master, proc = launch([])
    try:
        wait(master, rb"fungi\$ ")
        os.write(master,b"printf 'prompt\\n'; read -r x; printf 'reply-%s\\n' \"$x\"\n")
        run = wait(master, rb"(?s)\[run ([a-f0-9]{32})\].*?prompt\r?\n").group(1).decode()
    finally:
        close(master,proc)
    master, proc = launch(["--id",run])
    try:
        wait(master,rb"prompt\r?\n")
        os.write(master,b"kiwi\n")
        wait(master,rb"reply-kiwi\r?\n")
        assert proc.wait(timeout=5) == 0
    finally:
        close(master,proc)
    master, proc = launch([])
    try:
        wait(master, rb"fungi\$ ")
        os.write(master,b"printf 'working\\n'; sleep 30\n")
        wait(master,rb"\r?\nworking\r?\n")
        proc.send_signal(signal.SIGINT)
        wait(master,rb"\[exit 130\]")
        os.write(master,b"printf 'continued\\n'\n")
        wait(master,rb"\r?\ncontinued\r?\n")
    finally:
        close(master,proc)
    print("Shipped terminal: live prompt, client exit, reattach, input, interrupt and continuation passed",flush=True)
