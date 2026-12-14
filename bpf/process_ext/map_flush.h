/* SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause) */
#ifndef __PROCESS_EXT_MAP_FLUSH_H
#define __PROCESS_EXT_MAP_FLUSH_H

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <stdbool.h>
#include <bpf/libbpf.h>
#include <bpf/bpf.h>
#include "process_ext/types.h"
#include <arpa/inet.h>
#include "jsonl.h"

static const char *event_type_name(unsigned int type)
{
	switch (type) {
	case EVENT_TYPE_FILE_DELETE:    return "FILE_DELETE";
	case EVENT_TYPE_FILE_RENAME:   return "FILE_RENAME";
	case EVENT_TYPE_DIR_CREATE:    return "DIR_CREATE";
	case EVENT_TYPE_FILE_TRUNCATE: return "FILE_TRUNCATE";
	case EVENT_TYPE_CHDIR:         return "CHDIR";
	case EVENT_TYPE_WRITE:         return "WRITE";
	case EVENT_TYPE_NET_BIND:      return "NET_BIND";
	case EVENT_TYPE_NET_LISTEN:    return "NET_LISTEN";
	case EVENT_TYPE_NET_CONNECT:   return "NET_CONNECT";
	case EVENT_TYPE_NET_ACCEPT:    return "NET_ACCEPT";
	case EVENT_TYPE_DNS_QUERY:     return "DNS_QUERY";
	case EVENT_TYPE_PGRP_CHANGE:   return "PGRP_CHANGE";
	case EVENT_TYPE_SESSION_CREATE:return "SESSION_CREATE";
	case EVENT_TYPE_SIGNAL_SEND:   return "SIGNAL_SEND";
	case EVENT_TYPE_PROC_FORK:     return "PROC_FORK";
	case EVENT_TYPE_MMAP_SHARED:   return "MMAP_SHARED";
	case EVENT_TYPE_COW_FAULT:     return "COW_FAULT";
	default:                       return "UNKNOWN";
	}
}

static bool parse_fd_detail(const char *detail, int *fd_out)
{
	if (!detail || strncmp(detail, "fd=", 3) != 0)
		return false;

	char *end = NULL;
	long fd = strtol(detail + 3, &end, 10);
	if (end == detail + 3 || (end && *end != '\0'))
		return false;

	*fd_out = (int)fd;
	return true;
}

static bool resolve_fd_path(uint32_t pid, int fd, char *out, size_t out_size)
{
	char fd_link[64];
	char link_target[MAX_FILENAME_LEN];

	snprintf(fd_link, sizeof(fd_link), "/proc/%u/fd/%d", pid, fd);
	ssize_t n = readlink(fd_link, link_target, sizeof(link_target) - 1);
	if (n <= 0)
		return false;

	link_target[n] = '\0';
	strncpy(out, link_target, out_size - 1);
	out[out_size - 1] = '\0';
	return true;
}

static bool endpoint_address(const char *endpoint, char *address, size_t size)
{
	const char *end;
	const char *begin = endpoint;
	if (*begin == '[') {
		begin++;
		end = strchr(begin, ']');
	} else {
		end = strrchr(begin, ':');
	}
	if (!end || end <= begin || (size_t)(end - begin) >= size)
		return false;
	memcpy(address, begin, end - begin);
	address[end - begin] = '\0';
	return true;
}

static void print_summary_json(const struct agg_key *key, const struct agg_value *val)
{
	char detail_esc[MAX_FILENAME_LEN * 2];
	char detail_path[MAX_FILENAME_LEN];
	char extra_esc[MAX_FILENAME_LEN * 2];
	char comm_esc[TASK_COMM_LEN * 2];
	int fd = -1;
	bool parsed_fd = false;
	bool resolved_path = false;

	json_escape(val->extra, extra_esc, sizeof(extra_esc));
	json_escape(val->comm, comm_esc, sizeof(comm_esc));

	if (key->event_type == EVENT_TYPE_WRITE) {
		parsed_fd = parse_fd_detail(key->detail, &fd);
		if (parsed_fd)
			resolved_path = resolve_fd_path(key->pid, fd, detail_path, sizeof(detail_path));
	}

	if (resolved_path)
		json_escape(detail_path, detail_esc, sizeof(detail_esc));
	else
		json_escape(key->detail, detail_esc, sizeof(detail_esc));

	printf("{\"timestamp\":%llu,\"event\":\"SUMMARY\","
	       "\"comm\":\"%s\",\"pid\":%u,\"process_start_ns\":%llu,"
	       "\"type\":\"%s\",\"detail\":\"%s\","
	       "\"count\":%llu",
	       (unsigned long long)val->last_ts, comm_esc, key->pid,
	       (unsigned long long)key->process_start_ns,
	       event_type_name(key->event_type), detail_esc,
	       (unsigned long long)val->count);

	printf(",\"cgroup_id\":%llu,\"pidns\":%u,\"first_timestamp\":%llu",
	       (unsigned long long)key->cgroup_id, key->pidns,
	       (unsigned long long)val->first_ts);
	if (val->total_bytes > 0)
		printf(",\"total_bytes\":%llu", (unsigned long long)val->total_bytes);
	if (key->protocol) {
		const char *protocol = key->protocol == 6 ? "tcp" :
			key->protocol == 17 ? "udp" :
			key->protocol == 136 ? "udplite" :
			key->protocol == 1 ? "icmp" : "icmpv6";
		printf(",\"protocol\":\"%s\",\"port\":%u", protocol, key->port);
	}
	else if (key->event_type == EVENT_TYPE_NET_BIND)
		printf(",\"port\":%u", key->port);

	if (key->event_type == EVENT_TYPE_NET_LISTEN)
		printf(",\"local_endpoint\":\"%s\"", detail_esc);
	else if (key->event_type == EVENT_TYPE_NET_ACCEPT) {
		char local_esc[DETAIL_LEN * 2];
		json_escape(key->local_endpoint, local_esc, sizeof(local_esc));
		printf(",\"local_endpoint\":\"%s\",\"peer_endpoint\":\"%s\"", local_esc, detail_esc);
	}
	if (key->event_type == EVENT_TYPE_NET_BIND ||
	    key->event_type == EVENT_TYPE_NET_LISTEN ||
	    key->event_type == EVENT_TYPE_NET_ACCEPT) {
		char address[DETAIL_LEN];
		const char *local = key->event_type == EVENT_TYPE_NET_ACCEPT ?
			key->local_endpoint : key->detail;
		if (endpoint_address(local, address, sizeof(address)))
			printf(",\"address\":\"%s\"", address);
		if (key->event_type == EVENT_TYPE_NET_ACCEPT) {
			if (strchr(key->detail, ':') == strrchr(key->detail, ':') &&
			    endpoint_address(key->detail, address, sizeof(address)))
				printf(",\"peer\":\"%s\"", address);
			else if (strchr(key->detail, ':') != strrchr(key->detail, ':'))
				printf(",\"peer\":\"%s\"", detail_esc);
		}
	}

	if (key->event_type == EVENT_TYPE_WRITE && parsed_fd) {
		printf(",\"fd\":%d", fd);
		printf(",\"path_resolved\":%s", resolved_path ? "true" : "false");
	}

	if (extra_esc[0])
		printf(",\"extra\":\"%s\"", extra_esc);

	printf("}\n");
}

#define FLUSH_BATCH 64

static inline void flush_agg_map(int map_fd)
{
	struct agg_key deleted[FLUSH_BATCH];

	/*
	 * Deleting the entry that produced the next-key cursor invalidates that
	 * cursor for a hash map: the kernel may resume from the removed element
	 * and skip everything after it, so a sweep that deletes as it goes can
	 * print only the first few buckets and silently drop the rest. Collect
	 * the keys on this pass and delete them afterwards, as
	 * flush_pid_from_agg_map already does.
	 *
	 * One pass collects at most FLUSH_BATCH keys, and the map holds up to
	 * 16384 entries, so repeat the pass until it collects nothing: an entry
	 * that is printed but not deleted here would be printed again by the
	 * next flush with the same aggregate still attached to it.
	 */
	for (;;) {
		struct agg_key key = {}, next_key;
		struct agg_value val;
		size_t deleted_len = 0;

		while (bpf_map_get_next_key(map_fd, &key, &next_key) == 0) {
			if (bpf_map_lookup_elem(map_fd, &next_key, &val) == 0 && val.count > 0) {
				print_summary_json(&next_key, &val);
				deleted[deleted_len++] = next_key;
				/* The batch is full: stop walking, delete, and
				 * restart from the first key so the entries that
				 * remain are visited in the next pass. */
				if (deleted_len == FLUSH_BATCH)
					break;
			}
			key = next_key;
		}
		for (size_t i = 0; i < deleted_len; i++)
			bpf_map_delete_elem(map_fd, &deleted[i]);
		if (deleted_len < FLUSH_BATCH)
			break;
	}
	fflush(stdout);
}

static inline void flush_pid_from_agg_map(int map_fd, uint32_t target_pid)
{
	struct agg_key key = {}, next_key;
	struct agg_value val;
	struct agg_key to_delete[256];
	int del_count = 0;

	while (bpf_map_get_next_key(map_fd, &key, &next_key) == 0) {
		if (next_key.pid == target_pid) {
			if (bpf_map_lookup_elem(map_fd, &next_key, &val) == 0 && val.count > 0) {
				print_summary_json(&next_key, &val);
			}
			if (del_count < 256)
				to_delete[del_count++] = next_key;
		}
		key = next_key;
	}

	for (int i = 0; i < del_count; i++)
		bpf_map_delete_elem(map_fd, &to_delete[i]);
	fflush(stdout);
}

/* Render a wire-format question name in presentation form: labels joined
 * by '.', a trailing '.' after each complete label, and '.', '\\' and
 * non-printable bytes escaped as in zone files (\. \\ \DDD). Stops at the
 * root label, at a byte that is not a plain label length, or at len. */
static void dns_render_qname(const uint8_t *wire, size_t len, char *out, size_t out_size)
{
	size_t pos = 0, o = 0;

	if (out_size == 0)
		return;
#define DNS_PUT(c) do { if (o + 1 < out_size) out[o++] = (c); } while (0)
	while (pos < len) {
		uint8_t l = wire[pos++];
		if (l == 0) {
			if (o == 0)
				DNS_PUT('.');
			break;
		}
		if (l & 0xc0)
			break;
		uint8_t i;
		for (i = 0; i < l && pos < len; i++, pos++) {
			uint8_t c = wire[pos];
			if (c == '.' || c == '\\') {
				DNS_PUT('\\');
				DNS_PUT((char)c);
			} else if (c > 0x20 && c < 0x7f) {
				DNS_PUT((char)c);
			} else {
				DNS_PUT('\\');
				DNS_PUT('0' + c / 100);
				DNS_PUT('0' + (c / 10) % 10);
				DNS_PUT('0' + c % 10);
			}
		}
		if (i < l) /* the label was cut off */
			break;
		DNS_PUT('.');
	}
#undef DNS_PUT
	out[o] = '\0';
}

static const char *dns_qtype_name(uint16_t qtype, char *buf, size_t size)
{
	switch (qtype) {
	case 1:   return "A";
	case 2:   return "NS";
	case 5:   return "CNAME";
	case 6:   return "SOA";
	case 12:  return "PTR";
	case 15:  return "MX";
	case 16:  return "TXT";
	case 28:  return "AAAA";
	case 33:  return "SRV";
	case 35:  return "NAPTR";
	case 43:  return "DS";
	case 46:  return "RRSIG";
	case 48:  return "DNSKEY";
	case 64:  return "SVCB";
	case 65:  return "HTTPS";
	case 255: return "ANY";
	default:
		snprintf(buf, size, "TYPE%u", qtype); /* RFC 3597 form */
		return buf;
	}
}

static void print_dns_summary_json(const struct dns_key *key, const struct agg_value *val)
{
	char qname[DNS_QNAME_CAP * 4 + 2];
	char qname_esc[sizeof(qname) * 2];
	char comm_esc[TASK_COMM_LEN * 2];
	char addr[INET6_ADDRSTRLEN] = "?";
	char qtype_buf[16];
	size_t qlen = key->qname_len > DNS_QNAME_CAP ? DNS_QNAME_CAP : key->qname_len;
	bool truncated = key->flags & DNS_QUERY_TRUNCATED;
	bool malformed = key->flags & DNS_QUERY_MALFORMED;

	dns_render_qname(key->qname, qlen, qname, sizeof(qname));
	json_escape(qname, qname_esc, sizeof(qname_esc));
	json_escape(val->comm, comm_esc, sizeof(comm_esc));
	inet_ntop(key->family == 10 ? AF_INET6 : AF_INET, key->server, addr, sizeof(addr));

	printf("{\"timestamp\":%llu,\"event\":\"SUMMARY\","
	       "\"comm\":\"%s\",\"pid\":%u,\"process_start_ns\":%llu,"
	       "\"type\":\"DNS_QUERY\",\"detail\":\"%s\",\"count\":%llu,"
	       "\"cgroup_id\":%llu,\"pidns\":%u,\"first_timestamp\":%llu,"
	       "\"protocol\":\"udp\",\"server\":\"%s%s%s:%u\",\"qname\":\"%s\"",
	       (unsigned long long)val->last_ts, comm_esc, key->pid,
	       (unsigned long long)key->process_start_ns, qname_esc,
	       (unsigned long long)val->count, (unsigned long long)key->cgroup_id,
	       key->pidns, (unsigned long long)val->first_ts,
	       key->family == 10 ? "[" : "", addr, key->family == 10 ? "]" : "",
	       key->server_port, qname_esc);
	/* qtype follows the name, so it is known only when the name ended. */
	if (!truncated && !(malformed && key->qtype == 0))
		printf(",\"qtype\":\"%s\"", dns_qtype_name(key->qtype, qtype_buf, sizeof(qtype_buf)));
	printf(",\"truncated\":%s,\"malformed\":%s}\n",
	       truncated ? "true" : "false", malformed ? "true" : "false");
}

/* Same collect-then-delete passes as flush_agg_map, for the DNS map. */
static inline void flush_dns_map(int map_fd)
{
	struct dns_key deleted[FLUSH_BATCH];

	for (;;) {
		struct dns_key key = {}, next_key;
		struct agg_value val;
		size_t deleted_len = 0;

		while (bpf_map_get_next_key(map_fd, &key, &next_key) == 0) {
			if (bpf_map_lookup_elem(map_fd, &next_key, &val) == 0 && val.count > 0) {
				print_dns_summary_json(&next_key, &val);
				deleted[deleted_len++] = next_key;
				if (deleted_len == FLUSH_BATCH)
					break;
			}
			key = next_key;
		}
		for (size_t i = 0; i < deleted_len; i++)
			bpf_map_delete_elem(map_fd, &deleted[i]);
		if (deleted_len < FLUSH_BATCH)
			break;
	}
	fflush(stdout);
}

static inline void flush_pid_from_dns_map(int map_fd, uint32_t target_pid)
{
	struct dns_key to_delete[FLUSH_BATCH];

	for (;;) {
		struct dns_key key = {}, next_key;
		struct agg_value val;
		int del_count = 0;

		while (bpf_map_get_next_key(map_fd, &key, &next_key) == 0) {
			if (next_key.pid == target_pid) {
				if (bpf_map_lookup_elem(map_fd, &next_key, &val) == 0 && val.count > 0)
					print_dns_summary_json(&next_key, &val);
				to_delete[del_count++] = next_key;
				if (del_count == FLUSH_BATCH)
					break;
			}
			key = next_key;
		}
		for (int i = 0; i < del_count; i++)
			bpf_map_delete_elem(map_fd, &to_delete[i]);
		if (del_count < FLUSH_BATCH)
			break;
	}
	fflush(stdout);
}

/* Check and report overflow count, returns the total count across all CPUs */
static inline uint64_t check_overflow(int overflow_map_fd)
{
	uint32_t zero = 0;
	int num_cpus = libbpf_num_possible_cpus();
	if (num_cpus <= 0)
		num_cpus = 256; /* safe upper bound */

	uint64_t *counts = calloc(num_cpus, sizeof(uint64_t));
	if (!counts)
		return 0;

	uint64_t total = 0;
	if (bpf_map_lookup_elem(overflow_map_fd, &zero, counts) == 0) {
		for (int i = 0; i < num_cpus; i++)
			total += counts[i];
	}

	if (total > 0) {
		printf("{\"timestamp\":0,\"event\":\"WARNING\",\"comm\":\"\",\"pid\":0,"
		       "\"type\":\"AGG_MAP_OVERFLOW\",\"overflow_count\":%llu}\n",
		       (unsigned long long)total);
		fflush(stdout);
		/* Reset counters */
		memset(counts, 0, num_cpus * sizeof(uint64_t));
		bpf_map_update_elem(overflow_map_fd, &zero, counts, BPF_ANY);
	}

	free(counts);
	return total;
}

#endif /* __PROCESS_EXT_MAP_FLUSH_H */
