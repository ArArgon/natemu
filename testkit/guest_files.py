"""Files a guest fetches from this Mac over HTTP."""
import socket
import subprocess
import sys


def lan_address():
    """The host's address on its default route (what the guest reaches through slirp)."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.connect(('192.0.2.1', 9))    # no packet is sent
        return s.getsockname()[0]


def serve_files(directory):
    """An HTTP server for `directory` on the host's LAN address and a free port (other runners use 8000): the server and
    the guest's "address:port"."""
    import socket
    with socket.socket() as s:
        s.bind((lan_address(), 0))
        port = s.getsockname()[1]
    # `-m http.server` without getfqdn: it looks the address up before it listens, 35 s when the network's DNS server does not answer.
    serve = ('import http.server as h, socket, sys; socket.getfqdn = str; '
             'h.ThreadingHTTPServer((sys.argv[1], int(sys.argv[2])), h.SimpleHTTPRequestHandler).serve_forever()')
    server = subprocess.Popen([sys.executable, '-c', serve, lan_address(), str(port)], cwd=directory,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    return server, f'{lan_address()}:{port}'
