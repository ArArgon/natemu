#!/bin/sh
# The user's login on tty1: the Plasma Wayland session.
exec startplasma-wayland > /tmp/session.log 2>&1
