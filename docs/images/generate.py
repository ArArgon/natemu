"""Regenerate the README and benchmark diagrams with python3 docs/images/generate.py.

Edit scope(), comparison(), architecture(), benchmarks_m4() or benchmarks_gpu(), then commit
this file and the updated SVGs together. Pass --check to compare without writing any files.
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
    """Why not full-system emulation? Geometric mean % of Native VM on Apple M4 (4 vCPUs) vs guest OS scope."""
    svg = header(1160, 548, "Why not full-system emulation? — geometric mean % of Native VM on Apple M4",
                 "Geometric mean % of a 4-core Native VM on Apple M4 across Geekbench 6, Geekbench 7, 7-Zip, "
                 "Blender 5.3 and Linux kernel compilation. QEMU TCG is at 4%, natemu is at 46% with full x86 "
                 "support (Windows, Linux and more), and Arm Linux app translators cluster at 49% (Rosetta 2), "
                 "50% (FEX-Emu HW TSO) and 56%* (Box64, 4 of 5 suites).")
    add = svg.append

    def text(x, y, label, size, color=DIM, weight=400, anchor="start"):
        add(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
            f'font-weight="{weight}" fill="{color}">{escape(label)}</text>')

    def line(d, color="#2e3f57", width=1, dash=""):
        pattern = f' stroke-dasharray="{dash}"' if dash else ""
        add(f'<path d="{d}" stroke="{color}" stroke-width="{width}" fill="none" '
            f'stroke-linejoin="round" stroke-linecap="round"{pattern}/>')

    add('<defs><linearGradient id="natemu-col" x1="0" y1="0" x2="0" y2="1">'
        '<stop offset="0" stop-color="#63e6c0" stop-opacity="0.11"/>'
        '<stop offset="1" stop-color="#63e6c0" stop-opacity="0.02"/>'
        '</linearGradient></defs>')
    add('<rect x="1" y="1" width="1158" height="546" rx="18" fill="#0c1421" stroke="#34455c"/>')

    text(34, 45, "Why not full-system emulation?", 27, WHITE, 700)
    text(1126, 44, "Geometric mean % of Native VM  ·  Apple M4 (4 vCPUs)", 16, DIM, 400, "end")
    line("M34 66H1126", "#2c3e55")

    # Highlighted center column for natemu (sits cleanly below the 100% Native VM line)
    add('<rect x="396" y="136" width="336" height="390" rx="14" fill="url(#natemu-col)" stroke="#1f4c46" stroke-width="1.2"/>')
    line("M396 150V524 M732 150V524", "#2e3f57", 1.2, "4 6")

    # Y-axis: y=120 is 100%, y=440 is 0% (3.2 px per %)
    line("M98 440V106 M92 115L98 106L104 115", "#6f839e", 1.8)
    text(84, 125, "100%", 14.5, "#d2bfff", 700, "end")
    text(84, 285, "50%", 13.5, "#8fa3be", 400, "end")
    text(84, 444, "0%", 13.5, "#8fa3be", 400, "end")
    line("M108 280H1126", "#1e2d42", 1, "3 6")

    # 100% Native VM ceiling
    line("M108 120H552 M1076 120H1126", "#9d8ec3", 1.7, "5 7")
    add('<polygon points="578,110 588,120 578,130 568,120" fill="#d2bfff"/>')
    text(600, 127, "Native VM", 19, "#d2bfff", 700)
    text(1064, 127, "Arm guest, no x86 translation", 16, "#b7c7df", 400, "end")

    # Column 1: QEMU TCG (4.0% -> y=427)
    add('<circle cx="242" cy="427" r="9" fill="#7c93b5" stroke="#0c1421" stroke-width="3"/>')
    text(242, 376, "QEMU TCG", 22, BLUE, 700, "middle")
    text(242, 403, "4% · Also used by UTM", 16, DIM, 600, "middle")

    # Column 2: natemu (46.3% -> y=292)
    add('<circle cx="564" cy="292" r="24" fill="#63e6c0" fill-opacity="0.18"/>')
    add('<circle cx="564" cy="292" r="11" fill="#63e6c0" stroke="#0c1421" stroke-width="3"/>')
    text(564, 218, "natemu", 38, MINT, 700, "middle")
    text(564, 251, "46%", 22, "#e8fff7", 700, "middle")
    text(564, 346, "x86 apps + OS", 17, "#e8fff7", 600, "middle")
    text(564, 370, "~12× faster than QEMU TCG", 14, "#9bc9be", 400, "middle")

    # Column 3: App translators tightly clustered along centerline x=928
    # Box64* 56.0% -> y=261; FEX HW TSO 50.1% -> y=280; Rosetta 2 48.9% -> y=284
    text(928, 178, "App translators", 21, BLUE, 700, "middle")
    text(928, 200, "Arm Linux", 14, "#8fa3be", 400, "middle")
    line("M928 214V346", "#23344a", 1.2, "3 5")

    # Box64* (dotted hollow amber ring at x=928, y=261) -> label right
    add('<circle cx="928" cy="261" r="8.5" fill="#0c1421" stroke="#f5b971" stroke-width="2.6" stroke-dasharray="3.5 2.5"/>')
    line("M939 261H954", "#8a7356", 1.2, "3 2.5")
    text(960, 260, "Box64*  56%*", 15, "#fce2c2", 700)
    text(960, 276, "incomplete (4/5)", 12, "#8fa3be", 400)

    # FEX-Emu HW TSO (purple dot at x=935, y=280) -> angled leader down-right
    add('<circle cx="935" cy="280" r="8.5" fill="#d2bfff" stroke="#0c1421" stroke-width="2.6"/>')
    line("M942 286L954 306H960", "#7c6fa3", 1.2)
    text(966, 310, "FEX-Emu  50%", 15, "#e9dfff", 700)
    text(966, 326, "HW TSO", 12, "#a597cf", 400)

    # Rosetta 2 (blue dot at x=921, y=284) -> label left
    add('<circle cx="921" cy="284" r="8.5" fill="#9ebcff" stroke="#0c1421" stroke-width="2.6"/>')
    line("M910 284H896", "#6482b3", 1.2)
    text(890, 289, "Rosetta 2  49%", 15, "#d9e6ff", 700, "end")

    # Bottom scope axis
    line("M98 446H1126", "#4d607a", 1.5)
    for x, color, title, sub_color, subtitle in [
        (242, WHITE, "Many architectures", "#8fa3be", "Full emulation, any CPU"),
        (564, MINT, "Full x86 support", "#c9f7e8", "Windows, Linux and more"),
        (928, WHITE, "x86 apps only", "#8fa3be", "Requires an Arm OS"),
    ]:
        text(x, 482, title, 21, color, 700, "middle")
        text(x, 508, subtitle, 15.5, sub_color, 400, "middle")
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


def benchmarks_m4():
    """CPU performance on Apple M4: equal-width vertical columns highlighting natemu against app translators."""
    W, H = 1160, 476
    svg = header(
        W, H,
        "CPU performance on Apple M4 (% of Native VM)",
        "Equal-width vertical bars comparing natemu (full x86-64 OS) against Rosetta 2, FEX-Emu (HW TSO) and Box64 "
        "across 7-Zip, Geekbench 6 Single-Core, Geekbench 6 Multi-Core, Blender 5.3 CPU render and Linux kernel "
        "compilation on Apple M4 (4 vCPUs), normalized to a 4-core Native VM.",
    )
    add = svg.append

    def text(x, y, label, size=14, color=DIM, weight=400, anchor="start"):
        add(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
            f'font-weight="{weight}" fill="{color}">{escape(label)}</text>')

    add('<defs><linearGradient id="mint-bar" x1="0" y1="0" x2="0" y2="1">'
        '<stop offset="0" stop-color="#7ef2cf"/><stop offset="1" stop-color="#3cd4aa"/>'
        '</linearGradient></defs>')
    add(f'<rect x="1" y="1" width="{W-2}" height="{H-2}" rx="18" fill="#0c1421" stroke="#34455c"/>')

    text(34, 46, "CPU performance on Apple M4", 27, WHITE, 700)
    text(1126, 45, "% of Native VM (4 vCPUs)  ·  higher is better", 16, DIM, 400, "end")
    add('<path d="M34 66H1126" stroke="#2c3e55" stroke-width="1"/>')

    # Legend: natemu glowing mint pill; translators calm desaturated cool tones
    add('<rect x="34" y="79" width="228" height="28" rx="7" fill="#102d30" stroke="#35947f" stroke-width="1.3"/>')
    add('<rect x="46" y="88" width="16" height="10" rx="2.5" fill="#63e6c0"/>')
    text(70, 98, "natemu (full x86-64 OS)", 14, "#e8fff7", 700)

    text(284, 98, "App translators:", 13, "#6f839e", 400)
    for lx, color, label in [
        (394, "#5b7aa8", "Rosetta 2"),
        (502, "#635a8c", "FEX (HW TSO)"),
        (642, "#46586e", "Box64"),
    ]:
        add(f'<rect x="{lx}" y="88" width="13" height="10" rx="2.5" fill="{color}"/>')
        text(lx + 19, 98, label, 13.5, "#9fb2cc", 500)

    # Plot area: y=146 (100%) to y=366 (0%) -> 2.2 px per %
    top_y, base_y = 146, 366
    scale = (base_y - top_y) / 100.0
    add(f'<path d="M84 {top_y}H1126" stroke="#9d8ec3" stroke-width="1.8" stroke-dasharray="6 6"/>')
    text(72, top_y + 5, "100%", 13.5, "#d2bfff", 700, "end")
    text(1126, top_y - 9, "Native VM (4 cores)", 13.5, "#d2bfff", 700, "end")

    mid_y = top_y + int(50 * scale)
    add(f'<path d="M84 {mid_y}H1126" stroke="#1e2d42" stroke-width="1" stroke-dasharray="3 5"/>')
    text(72, mid_y + 5, "50%", 13, "#6f839e", 400, "end")
    add(f'<path d="M84 {base_y}H1126" stroke="#3c4f69" stroke-width="1.5"/>')
    text(72, base_y + 5, "0%", 13, "#6f839e", 400, "end")

    # Equal-width bars (30 px each, 7 px gap -> group width = 141 px) across 5 spacious groups
    groups = [
        ("Geekbench 6", "Single-Core", [50.6, 50.5, 61.0, 50.4], False),
        ("Geekbench 6", "Multi-Core (4T)", [51.0, 52.3, 62.1, 53.3], False),
        ("7-Zip", "4 threads", [71.8, 89.2, 88.0, 83.8], False),
        ("Blender 5.3*", "CPU render (4T)", [36.8, 45.4, 54.4, 41.9], False),
        ("Linux kernel", "compilation · 1.3× Rosetta", [32.5, 24.6, 17.7, None], True),
    ]
    bar_w, gap = 30, 7
    ref_colors = ["#5b7aa8", "#635a8c", "#46586e"]
    ref_txt = ["#9bb2d1", "#a39bc7", "#7d90aa"]

    for gi, (title, subtitle, vals, win_accent) in enumerate(groups):
        gx = 118 + gi * 202
        # Subtle highlight lane behind natemu's bar (same bar width!)
        lane_stroke = ' stroke="#265d53" stroke-width="1"' if win_accent else ""
        lane_op = "0.10" if win_accent else "0.06"
        add(f'<rect x="{gx-5}" y="{top_y+2}" width="{bar_w+10}" height="{base_y-top_y-2}" '
            f'rx="7" fill="#63e6c0" fill-opacity="{lane_op}"{lane_stroke}/>')

        for bi, val in enumerate(vals):
            bx = gx + bi * (bar_w + gap)
            cx = bx + bar_w / 2
            if val is None:
                text(cx, base_y - 8, "fail", 11.5, "#7d90aa", 500, "middle")
                continue
            bh = round(val * scale)
            by = base_y - bh
            pct_lbl = f"{int(val + 0.5)}%"
            if bi == 0:
                add(f'<rect x="{bx}" y="{by}" width="{bar_w}" height="{bh}" rx="5" fill="url(#mint-bar)"/>')
                text(cx, by - 9, pct_lbl, 15.5, MINT, 700, "middle")
            else:
                add(f'<rect x="{bx}" y="{by}" width="{bar_w}" height="{bh}" rx="4.5" fill="{ref_colors[bi-1]}"/>')
                text(cx, by - 7, pct_lbl, 11.5, ref_txt[bi-1], 500, "middle")

        center = gx + (4 * bar_w + 3 * gap) / 2
        text(center, base_y + 28, title, 16, WHITE, 700, "middle")
        text(center, base_y + 47, subtitle, 12.5, MINT if win_accent else "#8fa3be", 700 if win_accent else 400, "middle")

    text(34, 456, "Apple M4 · 4 vCPUs · Cold cache · *Blender vs 4-thread macOS", 12.5, "#7d90aa", 400)
    return svg


def benchmarks_gpu():
    """User-facing GPU performance on Apple M2 Max (30-core GPU): Linux Vulkan Geekbench GPU & Windows 10 3DMark."""
    W, H = 1160, 344
    svg = header(
        W, H,
        "GPU performance on Apple M2 Max (30-core GPU)",
        "User-facing GPU scores on Apple M2 Max (30-core GPU, 8 vCPUs): Linux Vulkan Geekbench 6 GPU "
        "(62,229, 51% of Native Metal) and Geekbench 7 GPU (51,854, 44% of Native Metal), plus Windows 10 3DMark "
        "Steel Nomad Light DX12 (5,392, 40 FPS) and Fire Strike Extreme DX11 (4,384; 4,487 Graphics, 9,451 Physics).",
    )
    add = svg.append

    def text(x, y, label, size=14, color=DIM, weight=400, anchor="start"):
        add(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
            f'font-weight="{weight}" fill="{color}">{escape(label)}</text>')

    add(f'<rect x="1" y="1" width="{W-2}" height="{H-2}" rx="18" fill="#0c1421" stroke="#34455c"/>')
    text(34, 45, "GPU performance", 27, WHITE, 700)
    text(1126, 44, "Apple M2 Max (30-core GPU)  ·  8 vCPUs", 16, DIM, 400, "end")
    add('<path d="M34 65H1126" stroke="#2c3e55" stroke-width="1"/>')

    # Left Card: Linux · Vulkan vs Native Metal
    add('<rect x="34" y="84" width="530" height="232" rx="14" fill="#111c2c" stroke="#263850"/>')
    text(58, 118, "Linux · Vulkan", 19, WHITE, 700)
    text(540, 117, "vs Native Metal", 13.5, "#8fa3be", 400, "end")

    for i, (label, pct, guest_s, native_s) in enumerate([
        ("Geekbench 6 GPU", 51.0, "62,229", "122,065 Metal"),
        ("Geekbench 7 GPU", 44.4, "51,854", "116,852 Metal"),
    ]):
        ry = 158 + i * 84
        text(58, ry, label, 16, WHITE, 600)
        text(540, ry, f"{int(pct + 0.5)}%", 17.5, MINT, 700, "end")
        add(f'<rect x="58" y="{ry+10}" width="482" height="16" rx="6" fill="#1b293d"/>')
        bw = round(482 * pct / 100.0)
        add(f'<rect x="58" y="{ry+10}" width="{bw}" height="16" rx="6" fill="{MINT}"/>')
        text(58, ry + 44, guest_s, 13.5, "#c9f7e8", 600)
        text(540, ry + 44, native_s, 13.5, "#9bb0cc", 400, "end")

    # Right Card: Windows 10 · 3DMark (high-contrast legible sub-scores!)
    add('<rect x="596" y="84" width="530" height="232" rx="14" fill="#111c2c" stroke="#263850"/>')
    text(620, 118, "Windows 10 · 3DMark", 19, WHITE, 700)
    text(1102, 117, "1440p · Valid", 13.5, "#8fa3be", 400, "end")

    # Tile 1: Steel Nomad Light (DX12)
    add('<rect x="620" y="136" width="234" height="162" rx="12" fill="#152336" stroke="#273d59"/>')
    add('<rect x="638" y="150" width="48" height="21" rx="5" fill="#102d30" stroke="#2c7566"/>')
    text(662, 165, "DX12", 12, MINT, 700, "middle")
    text(638, 193, "Steel Nomad Light", 16, WHITE, 700)
    text(638, 240, "5,392", 38, MINT, 700)
    text(638, 265, "40.0 FPS", 14.5, "#e8fff7", 600)
    text(638, 285, "Hot run  ·  5,116 cold", 13.5, "#b7c7df", 400)

    # Tile 2: Fire Strike Extreme (DX11)
    add('<rect x="868" y="136" width="234" height="162" rx="12" fill="#152336" stroke="#273d59"/>')
    add('<rect x="886" y="150" width="48" height="21" rx="5" fill="#1a2c47" stroke="#3c5b8a"/>')
    text(910, 165, "DX11", 12, BLUE, 700, "middle")
    text(886, 193, "Fire Strike Extreme", 16, WHITE, 700)
    text(886, 240, "4,384", 38, BLUE, 700)
    text(886, 265, "Graphics", 13.5, "#9bb0cc", 400)
    text(1084, 265, "4,487", 14.5, WHITE, 700, "end")
    text(886, 285, "Physics", 13.5, "#9bb0cc", 400)
    text(1084, 285, "9,451", 14.5, WHITE, 700, "end")
    return svg


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if any diagram is missing or stale")
    args = parser.parse_args()
    stale = []
    for name, draw in [
        ("scope", scope),
        ("comparison", comparison),
        ("architecture", architecture),
        ("benchmarks-m4", benchmarks_m4),
        ("benchmarks-gpu", benchmarks_gpu),
    ]:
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
