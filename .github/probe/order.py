"""What ext4 and XFS do with a page that was flushed half full and then filled,
and the pages after it. Run as root: order.py ext4|xfs"""
import os, re, shutil, subprocess, sys, time

fs, at = sys.argv[1], "/mnt/order"
tracing = "/sys/kernel/tracing"
if not os.path.exists(tracing + "/trace"):
    tracing = "/sys/kernel/debug/tracing"

def sh(*a, ok=True):
    r = subprocess.run(a, capture_output=True, text=True)
    if ok and r.returncode:
        raise SystemExit(f"{a}: {r.stdout}{r.stderr}")
    return r.stdout.strip()

def sysctl(v):
    for k in ("dirty_writeback_centisecs", "dirty_expire_centisecs"):
        open("/proc/sys/vm/" + k, "w").write(v)

def fresh():
    sh("umount", at, ok=False)
    os.makedirs(at, exist_ok=True)
    if os.path.exists("disk.img"):
        os.remove("disk.img")
    sh("truncate", "-s", "512M", "disk.img")
    opts = ["-b", "4096", "-E", "nodiscard,lazy_itable_init=0,lazy_journal_init=0"] if fs == "ext4" else ["-K"]
    sh("mkfs." + fs, "-q", *opts, "disk.img")
    sh("mount", "-o", "loop", "disk.img", at)
    sh("sync", "-f", at)

print("kernel", os.uname().release)
fresh()
print("mount", [l for l in open("/proc/mounts") if at in l][0].strip())
if fs == "ext4":
    out = sh("dumpe2fs", "-h", "disk.img")
    print("\n".join(l for l in out.splitlines() if re.match("Filesystem features|Block size|Default mount", l)))
    name = sh("findmnt", "-no", "SOURCE", at).split("/")[-1]
    print(open(f"/proc/fs/ext4/{name}/options").read().replace("\n", " "))

# 1. The kernel's own order.
sysctl("10")
dev = os.stat(at).st_dev
tag = f"{os.major(dev)},{os.minor(dev)} W"
fd = os.open(at + "/log", os.O_RDWR | os.O_CREAT)
end = 0
def add(n, size):
    global end
    for i in range(n):
        os.pwrite(fd, bytes([65 + i % 26]) * size, end)
        end += size
add(1, 1000); os.fdatasync(fd); time.sleep(0.5)
open(tracing + "/events/block/block_bio_queue/enable", "w").write("1")
open(tracing + "/tracing_on", "w").write("1")
first_late, seen, gaps = 0, 0, []
for turn in range(60):
    start = end // 4096
    if end % 4096 == 0:
        add(1, 1000); os.fdatasync(fd); continue
    open(tracing + "/trace", "w").write("")
    time.sleep(0.03 * (turn % 5))
    add(12, 1500)
    time.sleep(0.4)
    trace = open(tracing + "/trace").read().splitlines()
    os.fdatasync(fd)
    ext = sh("filefrag", "-e", "-v", at + "/log")
    where = {}
    for m in re.finditer(r"^\s*\d+:\s*(\d+)\.\.\s*(\d+):\s*(\d+)\.\.\s*(\d+):", ext, re.M):
        for k in range(int(m[2]) - int(m[1]) + 1):
            where[(int(m[3]) + k) * 8] = int(m[1]) + k
    order = []
    for l in trace:
        m = re.search(r"(\d+\.\d+): block_bio_queue: " + tag + r"\S* (\d+) \+ (\d+)", l)
        if m and int(m[2]) in where:
            order.append((where[int(m[2])], float(m[1])))
    if len(order) < 2:
        continue
    seen += 1
    if order[0][0] > start and any(p == start for p, _ in order):
        first_late += 1
        gaps.append(round(1e6 * ([t for p, t in order if p == start][0] - order[0][1])))
print(f"the kernel wrote a group in two pieces {seen} times; the page it starts in went last {first_late} times; microseconds between: {sorted(gaps)}")
open(tracing + "/events/block/block_bio_queue/enable", "w").write("0")
os.close(fd)

# 2. Later pages first, then another file is flushed, then the power goes: a
# copy of the disk as it is.
sysctl("0")
for commit in ("nothing", "another file"):
    fresh()
    fd = os.open(at + "/log", os.O_RDWR | os.O_CREAT); end = 0
    add(1, 1000); os.fdatasync(fd)
    add(12, 1500)
    print(sh("xfs_io", "-c", f"sync_range -w 4096 {end - 4096}", "-c", f"sync_range -b 4096 {end - 4096}", at + "/log"))
    if commit != "nothing":
        o = os.open(at + "/other", os.O_RDWR | os.O_CREAT); os.write(o, b"x"); os.fsync(o); os.close(o)
    shutil.copyfile("disk.img", "cut.img")
    os.makedirs("/mnt/cut", exist_ok=True)
    sh("mount", "-o", "loop" + (",nouuid" if fs == "xfs" else ""), "cut.img", "/mnt/cut")
    data = open("/mnt/cut/log", "rb").read()
    print(f"later pages first, then {commit} flushed: size {len(data)} of {end}; zeros in the first page {data[:4096].count(0)}, after it {data[4096:].count(0)}")
    sh("umount", "/mnt/cut"); os.close(fd)
sysctl("500")
