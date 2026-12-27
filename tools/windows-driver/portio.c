// Visual C++'s port instructions, out of line: the driver kit's headers only declare them, and clang has them in a header the kit does not use.
#define IN(name, type, op, reg) type name(unsigned short port) { type v; __asm__ volatile(op " %w1, %" reg "0" : "=a"(v) : "Nd"(port)); return v; }
#define OUT(name, type, op, reg) void name(unsigned short port, type v) { __asm__ volatile(op " %" reg "0, %w1" : : "a"(v), "Nd"(port)); }
IN(__inbyte, unsigned char, "inb", "b")
IN(__inword, unsigned short, "inw", "w")
IN(__indword, unsigned long, "inl", "k")
OUT(__outbyte, unsigned char, "outb", "b")
OUT(__outword, unsigned short, "outw", "w")
OUT(__outdword, unsigned long, "outl", "k")
