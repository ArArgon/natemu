"""Regenerate the three README diagrams with python3 docs/images/generate.py.

Edit scope(), comparison() or architecture(), then commit this file and the
updated SVGs together. Pass --check to compare without writing any files.
"""
import argparse
from pathlib import Path
from xml.sax.saxutils import escape

FONT = "Helvetica Neue, Helvetica, Arial, sans-serif"
WHITE, DIM = "#f2f6fc", "#c1ccda"
MINT, BLUE = "#63e6c0", "#9ebcff"


def header(width, height, title, description):
    return [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" aria-labelledby="title desc" font-family="{FONT}">',
        f'<title id="title">{escape(title)}</title>',
        f'<desc id="desc">{escape(description)}</desc>',
    ]


def scope():
    """Where natemu fits. The curve illustrates a trend, with no numeric scale."""
    svg = header(1160, 590, "CPU performance and the choice of guest OS",
                 "QEMU TCG emulates many CPU architectures. natemu runs x86 Windows and Linux on Apple Silicon. "
                 "App translators keep the existing kernel. Arm virtualization is a reference for Arm guests only.")
    add = svg.append
    dim, mint, blue, white = "#b7c7df", "#65e7c0", "#a7c7ff", "#f0f5ff"

    def text(x, y, label, size, color=dim, weight=400, anchor="start"):
        add(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
            f'font-weight="{weight}" fill="{color}">{escape(label)}</text>')

    def line(d, color="#3b4f67", width=1, dash=""):
        pattern = f' stroke-dasharray="{dash}"' if dash else ""
        add(f'<path d="{d}" stroke="{color}" stroke-width="{width}" fill="none" '
            f'stroke-linejoin="round" stroke-linecap="round"{pattern}/>')

    def point(x, y, color):
        add(f'<circle cx="{x}" cy="{y}" r="9" fill="{color}" stroke="#0b1420" stroke-width="3"/>')

    add(f'<defs><linearGradient id="curve"><stop stop-color="#92b9fd"/><stop offset=".4" stop-color="{mint}"/>'
        f'<stop offset="1" stop-color="{blue}"/></linearGradient></defs>')
    add('<rect x="1" y="1" width="1158" height="588" rx="18" fill="#0c1421" stroke="#34455c"/>')
    text(30, 44, "CPU performance", 27, white, 700)
    text(1128, 43, "Illustrative trend  ·  Performance varies by workload", 20, anchor="end")
    line("M30 66H1130")
    for x in (411, 759):
        line(f"M{x} 160V558", "#38475e", 1.2, "4 6")
    line("M104 459V103 M97 113L104 103L111 113", "#7d91ac", 2)
    text(88, 109, "Faster", 19, anchor="end")
    text(88, 465, "Slower", 19, anchor="end")

    line("M125 119H535 M1070 119H1132", "#9d8ec3", 1.7, "5 7")
    add('<path d="M563 109L573 119L563 129L553 119Z" fill="#d2bfff"/>')
    text(587, 127, "Native Arm VM", 22, "#d2bfff", 700)
    text(1055, 127, "Arm guest, no x86 translation", 20, anchor="end")
    line("M229 442C353 415 477 352 567 316S808 236 956 208", "url(#curve)", 3, "8 8")
    point(229, 442, blue)
    point(956, 208, blue)
    add(f'<circle cx="567" cy="316" r="19" fill="{mint}" fill-opacity=".14"/>')
    point(567, 316, mint)
    text(153, 362, "QEMU TCG", 27, blue, 700)
    text(153, 395, "Also used by UTM", 19)
    text(567, 215, "natemu", 42, mint, 700, "middle")
    text(567, 251, "6.8× QEMU TCG", 24, "#e8fff7", 700, "middle")
    text(567, 279, "12 workloads  ·  M4", 19, anchor="middle")
    text(567, 398, "Windows and Linux", 23, "#e8fff7", 600, "middle")
    text(567, 427, "on Apple Silicon", 21, anchor="middle")
    text(956, 278, "App translators", 26, blue, 700, "middle")
    apps = [("Prism", "Windows 11"), ("Rosetta", "macOS"), ("FEX", "Linux"), ("Box64", "Linux")]
    for i, (tool, system) in enumerate(apps):
        y = 321 + i * 37
        add(f'<circle cx="805" cy="{y-7}" r="4" fill="{blue}"/>')
        text(821, y, tool, 21, white, 600)
        text(1102, y, system, 20, anchor="end")
    line("M103 478H1132", "#61738c", 1.6)
    for x, color, title, subtitle in [
        (253, white, "Many apps + kernels", "Multiple CPU architectures"),
        (580, mint, "x86 apps + kernels", "Boot an x86-64 OS"),
        (951, white, "x86 apps only", "Keep the existing Arm OS"),
    ]:
        text(x, 522, title, 24, color, 700, "middle")
        text(x, 553, subtitle, 20, anchor="middle")
    return svg


# The two system diagrams share the same 1040-wide frame and 28-pixel icons.
ICONS = {
    "window": "M3 4H25Q27 4 27 6V23Q27 25 25 25H3Q1 25 1 23V6Q1 4 3 4Z M2 10H26 M6 7H6.3 M10 7H10.3",
    "memory": "M2 6H26V20H17L15 22H13L11 20H2Z M7 11V15 M14 11V15 M21 11V15 M5 24V25 M9 24V25 M19 24V25 M23 24V25",
    "order": "M1 8H25L19 2 M27 20H3L9 26",
    "registers": "M2 7H26 M2 21H26 M6 3V11 M21 17V25",
    "cpu": "M5 5H23V23H5Z M10 10H18V18H10Z M9 1V5 M15 1V5 M20 1V5 M9 23V27 M15 23V27 M20 23V27 "
           "M1 9H5 M1 15H5 M1 20H5 M23 9H27 M23 15H27 M23 20H27",
    "vm": "M2 9L14 2L26 9V21L14 27L2 21Z M2 9L14 15L26 9 M14 15V27",
    "code": "M8 6L1 14L8 22 M20 6L27 14L20 22 M17 3L11 25",
}


class Diagram:
    def __init__(self, height, title, description, caption):
        self.svg = header(1040, height, title, description)
        self.rect(1, 1, 1038, height - 2, 18, "#0d141f", "#34455c")
        self.icon(26, 19, "window", DIM)
        self.text(66, 42, "macOS", 23, WHITE, bold=True)
        self.text(1010, 41, caption, anchor="end")

    def rect(self, x, y, w, h, radius, fill, stroke):
        self.svg.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" '
                        f'fill="{fill}" stroke="{stroke}" stroke-width="1.5"/>')

    def text(self, x, y, label, size=20, color=DIM, *, bold=False, anchor="start", mono=False):
        font = "Menlo, Consolas, monospace" if mono else FONT
        weight = "bold" if bold else "normal"
        spacing = 1.4 if mono else 0
        self.svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-family="{font}" font-weight="{weight}" '
                        f'text-anchor="{anchor}" letter-spacing="{spacing}" fill="{color}">{escape(label)}</text>')

    def path(self, d, color, width=1.5):
        self.svg.append(f'<path d="{d}" stroke="{color}" stroke-linecap="round" stroke-linejoin="round" '
                        f'stroke-width="{width}" fill="none"/>')

    def icon(self, x, y, name, color):
        self.svg.append(f'<g transform="translate({x} {y})">')
        self.path(ICONS[name], color, 2.1)
        self.svg.append("</g>")

    def vertical_arrow(self, x, start, end, color, both=False):
        self.path(f"M{x} {start}L{x} {end}", color, 2.3)
        for tip in (end, start) if both else (end,):
            sign = 1 if tip > (start + end) / 2 else -1
            y = tip - sign * 8
            self.path(f"M{x-6*sign} {y}L{x} {tip}L{x+6*sign} {y}", color, 2.3)


def comparison():
    d = Diagram(508, "QEMU TCG and natemu on macOS",
                "Both translate x86 code to Arm. QEMU TCG executes it in a user process with a software MMU. "
                "natemu uses an Arm VM, shadow page tables and hardware memory ordering.",
                "One x86-64 guest, two execution models")

    def column(x, accent, fill, border, rule, title, subtitle, rows):
        d.svg.append(f'<g transform="translate({x} 66)">')
        d.rect(0, 0, 482, 313, 13, fill, border)
        d.text(23, 43, title, 31, accent, bold=True)
        d.text(23, 75, subtitle, 22, WHITE)
        d.path("M23 97H459", rule)
        for i, (icon, heading, detail) in enumerate(rows):
            y = 120 + i * 67
            d.icon(24, y, icon, accent)
            d.text(69, y + 12, heading, 22, WHITE, bold=True)
            d.text(69, y + 37, detail, 19)
        d.svg.append("</g>")
        d.vertical_arrow(x + 241, 383, 411, accent)

    column(26, BLUE, "#141f31", "#334b70", "#344964", "QEMU TCG", "ARM64 code in a user process", [
        ("memory", "Software address translation", "A software cache maps guest addresses."),
        ("order", "Software memory ordering", "The compiler adds barriers as needed."),
        ("registers", "Memory-mapped I/O", "Software detects register accesses."),
    ])
    column(532, MINT, "#102328", "#27574f", "#2b504d", "natemu", "ARM64 code in a hardware VM", [
        ("memory", "Shadow page tables", "The Arm MMU translates guest addresses."),
        ("order", "Hardware memory ordering", "Apple’s TSO mode provides x86 ordering."),
        ("registers", "Memory-mapped I/O", "Register accesses trap into the runtime."),
    ])
    d.rect(26, 416, 988, 67, 11, "#141f30", "#34455c")
    d.icon(49, 435, "cpu", DIM)
    d.text(95, 458, "Apple Silicon", 24, WHITE, bold=True)
    d.text(987, 458, "Both execute translated code on the same processor.", 21, anchor="end")
    return d.svg


def architecture():
    d = Diagram(604, "Inside natemu on macOS",
                "The Arm virtual machine and the natemu host process run under macOS. Guest applications and kernel "
                "run translated at EL0. The EL1 runtime handles faults, interrupts, shadow paging and baseline "
                "compilation. The host compiles optimized code and emulates devices.", "Apple Silicon")

    # Inside the Arm VM
    d.rect(26, 66, 521, 511, 13, "#102328", "#27574f")
    d.icon(46, 86, "vm", MINT)
    d.text(85, 109, "Arm VM", 26, MINT, bold=True)
    d.text(525, 108, "Hypervisor.framework", 19, anchor="end")
    d.rect(45, 132, 483, 112, 10, "#112d30", "#306659")
    d.text(65, 164, "EL0", 16, MINT, bold=True, mono=True)
    d.text(122, 164, "Translated code", 23, WHITE, bold=True)
    d.text(65, 197, "The x86 kernel and its applications")
    d.text(65, 222, "execute as ARM64 code.")
    d.vertical_arrow(210, 249, 308, MINT)
    d.text(196, 285, "Traps and faults", 19, anchor="end")
    d.vertical_arrow(363, 308, 249, MINT)
    d.text(377, 285, "Resume", 19)
    d.rect(45, 313, 483, 244, 10, "#112d30", "#306659")
    d.text(65, 348, "EL1", 16, MINT, bold=True, mono=True)
    d.text(122, 348, "natemu runtime", 23, WHITE, bold=True)
    for i, (icon, label) in enumerate([
        ("code", "Baseline compiler and block linking"),
        ("memory", "Shadow paging and MMIO"),
        ("registers", "Exceptions and interrupt delivery"),
    ]):
        y = 371 + i * 46
        d.icon(65, y, icon, MINT)
        d.text(108, y + 23, label, color=WHITE)
    d.path("M65 505H508", "#306659")
    d.text(65, 539, "Translated code is shared across vCPUs.")

    # Host process and communication with EL1
    d.rect(701, 66, 313, 409, 13, "#141f31", "#334b70")
    d.icon(721, 86, "window", BLUE)
    d.text(760, 109, "Host process", 26, BLUE, bold=True)
    d.rect(720, 132, 275, 194, 10, "#192b47", "#3b567f")
    d.text(738, 167, "FEX-based compiler", 22, WHITE, bold=True)
    d.text(738, 201, "Handles complex blocks")
    d.text(738, 227, "and optimizes frequently")
    d.text(738, 253, "executed code.")
    d.path("M738 272H976", "#3b567f")
    d.text(738, 305, "Persistent code cache", color=WHITE)
    d.rect(720, 346, 275, 110, 10, "#192b47", "#3b567f")
    d.text(738, 377, "Virtual devices", 22, WHITE, bold=True)
    d.text(738, 410, "Disk, network, audio,")
    d.text(738, 435, "display and input")
    d.path("M533 382H624V225H715 M541 376L533 382L541 388 M707 219L715 225L707 231", BLUE, 2.3)
    d.text(624, 182, "Host", 18, BLUE, bold=True, anchor="middle")
    d.text(624, 205, "compilation", 18, BLUE, bold=True, anchor="middle")
    d.path("M533 431L715 431", BLUE, 2.3)
    d.path("M707 437L715 431L707 425", BLUE, 2.3)
    d.path("M541 425L533 431L541 437", BLUE, 2.3)
    d.text(624, 419, "Device I/O", 18, BLUE, bold=True, anchor="middle")
    d.vertical_arrow(858, 460, 501, DIM, both=True)
    d.rect(701, 506, 313, 71, 10, "#141f30", "#34455c")
    d.text(857, 536, "Viewer and 3D renderer", 21, WHITE, bold=True, anchor="middle")
    d.text(857, 561, "Optional macOS processes", 19, anchor="middle")
    return d.svg


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if any diagram is missing or stale")
    args = parser.parse_args()
    stale = []
    for name, draw in [("scope", scope), ("comparison", comparison), ("architecture", architecture)]:
        path = Path(__file__).with_name(f"natemu-{name}.svg")
        data = ("\n".join(draw()) + "\n</svg>\n").encode("utf-8")
        if path.is_file() and path.read_bytes() == data:
            continue
        if args.check:
            stale.append(path.name)
        else:
            path.write_bytes(data)
    if stale:
        raise SystemExit("Regenerate with python3 docs/images/generate.py: " + ", ".join(stale))


if __name__ == "__main__":
    main()
