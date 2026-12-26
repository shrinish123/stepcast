# Pastes a command file into an interactive shell on a pseudo-terminal, as a
# person pasting from the clipboard would, then presses Enter. Prints JSON:
# whether the command ran (curl is a function that prints CURLRAN) and
# which PWNED-* files appeared in `dir`.
# Usage: python3 paste.py <command file> <bash|zsh> <on|off: bracketed paste> <dir>
import fcntl, glob, json, os, pty, select, sys, time

cmdfile, shell, bracket, folder = sys.argv[1], sys.argv[2], sys.argv[3] == 'on', sys.argv[4]
cmd = open(cmdfile, encoding='utf-8', errors='surrogateescape').read()
pid, fd = pty.fork()
if pid == 0:
    env = {'PATH': '/usr/bin:/bin', 'HOME': folder, 'PS1': '$ ', 'TERM': 'xterm'}
    if shell == 'bash':
        os.execve('/bin/bash', ['bash', '--norc', '--noprofile', '-i'], env)
    os.execve('/bin/zsh', ['zsh', '-f', '-i'], env)


# The pty is non-blocking: a write that would fill it waits while what the
# shell printed is read, so a large paste cannot deadlock with a shell that
# is blocked writing its echo.
fcntl.fcntl(fd, fcntl.F_SETFL, fcntl.fcntl(fd, fcntl.F_GETFL) | os.O_NONBLOCK)


def pump(data=b'', seconds=0.0):
    """Writes `data` while reading, then reads for `seconds` more; returns what was read."""
    out = b''
    end = None if data else time.time() + seconds
    while end is None or time.time() < end:
        readable, writable, _ = select.select([fd], [fd] if data else [], [], 0.05)
        if readable:
            try:
                out += os.read(fd, 65536)
            except (BlockingIOError, OSError):
                pass
        if writable and data:
            try:
                data = data[os.write(fd, data[:1024]):]
            except BlockingIOError:
                pass
        if end is None and not data:
            end = time.time() + seconds
    return out


pump(seconds=1.0)
setup = 'curl() { echo CURLRAN; }\n'
if shell == 'zsh' and not bracket:
    setup += 'unset zle_bracketed_paste\n'
pump(setup.encode(), 0.5)
data = cmd.encode('utf-8', 'surrogateescape')
if bracket:
    data = b'\x1b[200~' + data + b'\x1b[201~'
pump(data, 1.0)
out = pump(b'\n', 1.5)
pump(b'\x03exit\n', 0.5)
try:
    os.kill(pid, 9)
except OSError:
    pass
text = out.decode('utf-8', 'replace')
print(json.dumps({'ran': 'CURLRAN' in text, 'pwned': [os.path.basename(f) for f in glob.glob(os.path.join(folder, 'PWNED-*'))]}))
