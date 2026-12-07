"""The guest kernel's printk ring buffer, with timestamps in guest seconds.

    drgn -c CORE -s VMLINUX dmesg.py [LAST_N]
"""
import sys

from drgn.helpers.linux.printk import get_printk_records

records = list(get_printk_records(prog))
if len(sys.argv) > 1:
    records = records[-int(sys.argv[1]):]
for record in records:
    text = record.text.decode(errors="replace")
    print(f"[{record.timestamp // 1_000_000_000:5}.{record.timestamp % 1_000_000_000 // 1000:06}] {text}")
