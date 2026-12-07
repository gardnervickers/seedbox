"""Open sockets by task and descriptor: family, type, TCP state, addresses,
and for TCP connections the bytes queued to send, sent but unacknowledged
and received but unread, with the retransmission count and backoff.

    drgn -c CORE -s VMLINUX sockets.py
"""
import socket
import struct

from drgn import cast
from drgn.helpers.linux.fs import for_each_file
from drgn.helpers.linux.pid import for_each_task

TCP_STATES = ["", "ESTABLISHED", "SYN_SENT", "SYN_RECV", "FIN_WAIT1", "FIN_WAIT2", "TIME_WAIT",
              "CLOSE", "CLOSE_WAIT", "LAST_ACK", "LISTEN", "CLOSING", "NEW_SYN_RECV"]
TYPES = {1: "STREAM", 2: "DGRAM", 3: "RAW", 5: "SEQPACKET"}
FAMILIES = {1: "unix", 2: "inet", 10: "inet6", 16: "netlink", 17: "packet"}
socket_fops = prog["socket_file_ops"].address_of_()


def ipv4(be32):
    return socket.inet_ntoa(struct.pack("<I", be32))


def ipv6(addr):
    return socket.inet_ntop(socket.AF_INET6, bytes(addr.in6_u.u6_addr8))


def describe(sk):
    common = sk.__sk_common
    family = common.skc_family.value_()
    state = common.skc_state.value_()
    text = f"{FAMILIES.get(family, family):6} {TYPES.get(sk.sk_type.value_(), sk.sk_type.value_()):9}"
    if family in (2, 10):
        local_port = common.skc_num.value_()
        remote_port = socket.ntohs(common.skc_dport.value_())
        if family == 2:
            local, remote = ipv4(common.skc_rcv_saddr.value_()), ipv4(common.skc_daddr.value_())
        else:
            local, remote = ipv6(common.skc_v6_rcv_saddr), ipv6(common.skc_v6_daddr)
        name = TCP_STATES[state] if sk.sk_protocol.value_() == 6 and state < len(TCP_STATES) else state
        text += f" {name!s:12} {local}:{local_port} -> {remote}:{remote_port}"
    elif family == 1:
        unix = cast("struct unix_sock *", sk)
        path = ""
        if unix.addr:
            raw = bytes(unix.addr.name[0].sun_path)
            path = raw.split(b"\0", 1)[0].decode(errors="replace") or "@" + raw[1:].split(b"\0", 1)[0].decode(errors="replace")
        text += f" {'':12} {path}"
    if family in (2, 10) and sk.sk_protocol.value_() == 6 and state not in (10, 12):
        tp = cast("struct tcp_sock *", sk)
        icsk = cast("struct inet_connection_sock *", sk)
        seq = lambda a, b: (a.value_() - b.value_()) & 0xFFFFFFFF
        text += (f"  sendq {seq(tp.write_seq, tp.snd_una)} unacked {seq(tp.snd_nxt, tp.snd_una)}"
                 f" recvq {seq(tp.rcv_nxt, tp.copied_seq)} retrans {icsk.icsk_retransmits.value_()}"
                 f" backoff {icsk.icsk_backoff.value_()}")
    return text


count = 0
for task in for_each_task(prog):
    if task.pid != task.tgid or not task.files:
        continue
    comm = task.comm.string_().decode(errors="replace")
    for fd, file in for_each_file(task):
        if file.f_op != socket_fops:
            continue
        sock = cast("struct socket *", file.private_data)
        if not sock.sk:
            continue
        count += 1
        print(f"{task.pid.value_():6} {comm:16} fd {fd:<4} {describe(sock.sk)}")
print(f"{count} sockets")
