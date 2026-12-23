"""The pinned Debian kernel the installed-Linux tests boot: its release, its bzImage's hash and its package's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401

KVER = '6.12.107+deb13-amd64'
KERNEL_SHA = '2b2358b37674d2505350528875bb17afae2a36522a9e8a9417eaca65a7da0e08'      # = tools/play/build.sh's, the netboot bzImage (debian-netboot-linux)
KERNEL_DEB_SHA = '7794643cf4560de2a7e3b069e8ca8511ad2a568d652ea285f0fe051f79bc9e99'    # its package (debian-kernel-deb)
