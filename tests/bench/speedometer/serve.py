# The Speedometer cases' guest web server (tests/bench/run_speedometer.py): serves /sp on 127.0.0.1:8080 and prints each
# POST of hook.js as one console line, "SP <path> <body>"; exits after /done (the results or an error).
import functools, http.server, json, os


def dump_maps():
    try:
        if 'spmaps=1' not in open('/proc/cmdline').read().split():
            return
    except Exception:
        return
    for pid in sorted(p for p in os.listdir('/proc') if p.isdigit()):
        try:
            maps = open(f'/proc/{pid}/maps').read().splitlines()
        except Exception:
            continue
        if not maps:
            continue
        try:
            comm = open(f'/proc/{pid}/comm').read().strip()
        except Exception:
            comm = ''
        try:
            cmd = open(f'/proc/{pid}/cmdline', 'rb').read().replace(b'\0', b' ').decode(errors='replace').strip()
        except Exception:
            cmd = ''
        utime = stime = '0'
        try:
            stat = open(f'/proc/{pid}/stat').read()
            fields = stat[stat.rfind(') ') + 2:].split()
            utime, stime = fields[11], fields[12]
        except Exception:
            pass
        print(f'SP-PROC pid={pid} utime={utime} stime={stime} comm={json.dumps(comm)} cmd={json.dumps(cmd)}')
        for line in maps:
            print(f'SP-MAP {pid} {line}')
    print('SP-MAP-DONE', flush=True)


class H(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a): pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('Content-Length', 0))).decode(errors='replace')
        self.send_response(204); self.end_headers()
        print(f'\nSP {self.path} {body}', flush=True)     # (a leading newline: a long line has lost its own end on the console)
        if self.path == '/done':
            dump_maps()
            os._exit(0)


http.server.ThreadingHTTPServer(('127.0.0.1', 8080), functools.partial(H, directory='/sp')).serve_forever()
