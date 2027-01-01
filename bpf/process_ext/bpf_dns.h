/* SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause */
#ifndef __PROCESS_EXT_BPF_DNS_H
#define __PROCESS_EXT_BPF_DNS_H

/*
 * DNS questions sent over UDP to port 53 (--trace-dns).
 *
 * udp_sendmsg/udpv6_sendmsg see every UDP send, whichever syscall made it
 * (send, sendto, sendmsg, sendmmsg, write on a connected socket). Only the
 * header and the first question are read; answers are never parsed. TCP DNS
 * is not covered: a TCP send can hold a partial frame or several frames.
 */

#define DNS_MAX_LABELS 128 /* a label takes at least 2 bytes of DNS_QNAME_CAP */

/* Kernels from 6.4 name the iovec pointer __iov; older ones call it iov. */
struct iov_iter___new {
	const struct iovec *__iov;
} __attribute__((preserve_access_index));

/* Start of the user buffer at the iterator's position, and the bytes left
 * in that first segment. Only user-backed iterators are read. */
static __always_inline const void *dns_user_payload(struct msghdr *msg, u64 *seg_len)
{
	struct iov_iter *it = &msg->msg_iter;
	u64 off;

	if (!bpf_core_field_exists(it->iter_type))
		return NULL;
	u8 type = BPF_CORE_READ(it, iter_type);
	off = BPF_CORE_READ(it, iov_offset);
	if (bpf_core_enum_value_exists(enum iter_type, ITER_UBUF) &&
	    type == bpf_core_enum_value(enum iter_type, ITER_UBUF)) {
		*seg_len = BPF_CORE_READ(it, count);
		return (const u8 *)BPF_CORE_READ(it, ubuf) + off;
	}
	if (type != bpf_core_enum_value(enum iter_type, ITER_IOVEC))
		return NULL;

	const struct iovec *iov;
	struct iov_iter___new *nit = (void *)it;
	if (bpf_core_field_exists(nit->__iov))
		iov = BPF_CORE_READ(nit, __iov);
	else
		iov = BPF_CORE_READ(it, iov);
	if (!iov)
		return NULL;
	u64 len = BPF_CORE_READ(iov, iov_len);
	if (len <= off)
		return NULL;
	*seg_len = len - off;
	return (const u8 *)BPF_CORE_READ(iov, iov_base) + off;
}

/* Destination of this send: msg_name when given (a kernel copy by now),
 * else the connected peer. Returns false when it is not a DNS server. */
static __always_inline bool dns_destination(struct sock *sk, struct msghdr *msg,
					     bool v6_hook, struct dns_key *key)
{
	void *name = BPF_CORE_READ(msg, msg_name);
	u16 family = 0;

	if (name) {
		bpf_probe_read_kernel(&family, sizeof(family), name);
		if (family == 2) {
			struct sockaddr_in sin = {};
			bpf_probe_read_kernel(&sin, sizeof(sin), name);
			key->server_port = __builtin_bswap16(sin.sin_port);
			__builtin_memcpy(key->server, &sin.sin_addr.s_addr, 4);
		} else if (family == 10) {
			struct sockaddr_in6 sin6 = {};
			bpf_probe_read_kernel(&sin6, sizeof(sin6), name);
			key->server_port = __builtin_bswap16(sin6.sin6_port);
			__builtin_memcpy(key->server, &sin6.sin6_addr, 16);
		} else {
			return false;
		}
	} else {
		family = BPF_CORE_READ(sk, __sk_common.skc_family);
		key->server_port = __builtin_bswap16(BPF_CORE_READ(sk, __sk_common.skc_dport));
		if (family == 10 && v6_hook) {
			BPF_CORE_READ_INTO((struct in6_addr *)key->server, sk,
					   __sk_common.skc_v6_daddr);
		} else {
			u32 ip = BPF_CORE_READ(sk, __sk_common.skc_daddr);
			__builtin_memcpy(key->server, &ip, 4);
			family = 2;
		}
	}

	if (v6_hook) {
		/* udpv6_sendmsg hands AF_INET and v4-mapped destinations to
		 * udp_sendmsg, whose probe reports them. */
		if (family != 10)
			return false;
		const u32 *w = (const u32 *)key->server;
		if (w[0] == 0 && w[1] == 0 && w[2] == __builtin_bswap32(0x0000ffff))
			return false;
	}
	key->family = family;
	return key->server_port == 53;
}

/* One byte of the captured packet. The barrier keeps the compiler from
 * dropping the mask when it can prove the index is already in range; the
 * verifier does not track that proof through the 32-bit index copies, and
 * rejects the read as outside the map value without the mask. */
static __always_inline u8 dns_pkt_byte(const u8 *pkt, u32 off)
{
	barrier_var(off);
	return pkt[off & (DNS_PKT_CAP - 1)];
}

static __always_inline void dns_parse_question(struct dns_scratch *s, u32 captured,
					       bool more_than_captured)
{
	struct dns_key *key = &s->key;
	u8 *pkt = s->pkt;

	if (captured < DNS_HDR_LEN) {
		key->flags = DNS_QUERY_MALFORMED;
		return;
	}
	u16 qdcount = ((u16)pkt[4] << 8) | pkt[5];
	if ((pkt[2] & 0x80) || qdcount == 0) /* a response, or no question */
		key->flags |= DNS_QUERY_MALFORMED;

	u32 avail = captured - DNS_HDR_LEN;
	u32 pos = 0;
	bool ended = false;
	for (int i = 0; i < DNS_MAX_LABELS; i++) {
		if (pos >= avail || pos >= DNS_QNAME_CAP)
			break;
		u8 l = dns_pkt_byte(pkt, DNS_HDR_LEN + pos);
		if (l == 0) {
			pos++;
			ended = true;
			break;
		}
		if (l & 0xc0) { /* compression or a reserved label type */
			key->flags |= DNS_QUERY_MALFORMED;
			break;
		}
		pos += l + 1;
	}

	if (ended) {
		if (pos + 4 > avail) {
			key->flags |= DNS_QUERY_MALFORMED;
		} else {
			key->qtype = ((u16)dns_pkt_byte(pkt, DNS_HDR_LEN + pos) << 8) |
				     dns_pkt_byte(pkt, DNS_HDR_LEN + pos + 1);
		}
	} else if (!(key->flags & DNS_QUERY_MALFORMED)) {
		/* Ran past the name bound, or past what was read of a longer
		 * payload: truncated. Ran past the end of the payload: malformed. */
		if (pos >= DNS_QNAME_CAP || (pos >= avail && more_than_captured))
			key->flags |= DNS_QUERY_TRUNCATED;
		else
			key->flags |= DNS_QUERY_MALFORMED;
	}

	if (pos > avail)
		pos = avail;
	if (pos > DNS_QNAME_CAP)
		pos = DNS_QNAME_CAP;
	u64 copy_len = pos;
	barrier_var(copy_len);
	copy_len &= 0x1ff;
	if (copy_len > DNS_QNAME_CAP)
		copy_len = DNS_QNAME_CAP;
	if (copy_len > 0)
		bpf_probe_read_kernel(key->qname, (u32)copy_len, pkt + DNS_HDR_LEN);
	key->qname_len = pos;
}

static __always_inline int trace_dns_send(struct sock *sk, struct msghdr *msg,
					  u64 len, bool v6_hook)
{
	u32 zero = 0;

	if (!trace_dns || !sk || !msg || !is_event_tracked())
		return 0;
	struct dns_scratch *s = bpf_map_lookup_elem(&dns_scratch_map, &zero);
	if (!s)
		return 0;
	__builtin_memset(&s->key, 0, sizeof(s->key));
	if (!dns_destination(sk, msg, v6_hook, &s->key))
		return 0;

	u64 seg = 0;
	const void *base = dns_user_payload(msg, &seg);
	if (!base)
		return 0;
	if (seg > len)
		seg = len;
	u32 n = seg > DNS_PKT_CAP ? DNS_PKT_CAP : (u32)seg;
	if (n > 0 && n <= DNS_PKT_CAP && bpf_probe_read_user(s->pkt, n, base) < 0)
		return 0;
	dns_parse_question(s, n, len > n);

	struct dns_key *key = &s->key;
	key->pid = bpf_get_current_pid_tgid() >> 32;
	key->process_start_ns = current_process_start_ns();
	key->cgroup_id = bpf_get_current_cgroup_id();
	u32 nr;
	current_pid_namespace(&key->pidns, &nr);

	struct agg_value *val = bpf_map_lookup_elem(&dns_agg_map, key);
	if (val) {
		__sync_fetch_and_add(&val->count, 1);
		val->last_ts = bpf_ktime_get_ns();
		bpf_get_current_comm(val->comm, sizeof(val->comm));
		return 0;
	}
	struct agg_value new_val = {};
	new_val.count = 1;
	new_val.first_ts = bpf_ktime_get_ns();
	new_val.last_ts = new_val.first_ts;
	bpf_get_current_comm(new_val.comm, sizeof(new_val.comm));
	if (bpf_map_update_elem(&dns_agg_map, key, &new_val, BPF_NOEXIST) < 0) {
		u64 *overflow = bpf_map_lookup_elem(&agg_overflow_count, &zero);
		if (overflow)
			__sync_fetch_and_add(overflow, 1);
	}
	return 0;
}

SEC("kprobe/udp_sendmsg")
int BPF_KPROBE(trace_dns_udp_sendmsg, struct sock *sk, struct msghdr *msg, size_t len)
{
	return trace_dns_send(sk, msg, len, false);
}

SEC("kprobe/udpv6_sendmsg")
int BPF_KPROBE(trace_dns_udpv6_sendmsg, struct sock *sk, struct msghdr *msg, size_t len)
{
	return trace_dns_send(sk, msg, len, true);
}

#endif /* __PROCESS_EXT_BPF_DNS_H */
