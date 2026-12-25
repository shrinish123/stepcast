# Pastes a command file into an interactive shell on a pseudo-terminal, as a
# person pasting from the clipboard would, then presses Enter. Prints JSON:
# whether the command ran (curl is a function that prints CURLRAN) and
# which PWNED-* files appeared in `dir`.
# Usage: python3 paste.py <command file> <bash|zsh> <on|off: bracketed paste> <dir>
import glob, json, os, pty, select, sys, time

cmdfile, shell, bracket, folder = sys.argv[1], sys.argv[2], sys.argv[3] == 'on', sys.argv[4]
cmd = open(cmdfile, encoding='utf-8', errors='surrogateescape').read()
pid, fd = pty.fork()
if pid == 0:
    env = {'PATH': '/usr/bin:/bin', 'HOME': folder, 'PS1': '$ ', 'TERM': 'xterm'}
    if shell == 'bash':
        os.execve('/bin/bash', ['bash', '--norc', '--noprofile', '-i'], env)
    os.execve('/bin/zsh', ['zsh', '-f', '-i'], env)


def drain(seconds):
    end = time.time() + seconds
    out = b''
    while time.time() < end:
        ready, _, _ = select.select([fd], [], [], 0.05)
        if ready:
            try:
                out += os.read(fd, 65536)
            except OSError:
                break
    return out


drain(1.0)
setup = 'curl() { echo CURLRAN; }\n'
if shell == 'zsh' and not bracket:
    setup += 'unset zle_bracketed_paste\n'
os.write(fd, setup.encode())
drain(0.5)
data = cmd.encode('utf-8', 'surrogateescape')
if bracket:
    data = b'\x1b[200~' + data + b'\x1b[201~'
for i in range(0, len(data), 4096):
    os.write(fd, data[i:i + 4096])
    drain(0.05)
drain(1.0)
os.write(fd, b'\n')
out = drain(1.5)
os.write(fd, b'\x03exit\n')
drain(0.5)
try:
    os.kill(pid, 9)
except OSError:
    pass
text = out.decode('utf-8', 'replace')
print(json.dumps({'ran': 'CURLRAN' in text, 'pwned': [os.path.basename(f) for f in glob.glob(os.path.join(folder, 'PWNED-*'))]}))
