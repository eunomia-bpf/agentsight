/* SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause) */
#ifndef __PROCESS_EXT_TYPES_H
#define __PROCESS_EXT_TYPES_H

#include "process.h"

#define DETAIL_LEN 64
#define MAX_TRACKED_CGROUPS 16384

struct agg_key {
	__u32 pid;
	__u32 event_type;
	__u64 process_start_ns;
	char detail[DETAIL_LEN];
	__u16 port;      /* assigned local port for successful datagram binds */
	__u8 protocol;   /* IP protocol; zero for existing summary records */
	char local_endpoint[DETAIL_LEN];
	__u64 cgroup_id;
	__u32 pidns;
};

struct agg_value {
	__u64 count;
	__u64 total_bytes;
	__u64 first_ts;
	__u64 last_ts;
	char comm[TASK_COMM_LEN];
	char extra[MAX_FILENAME_LEN];
};

/* One DNS question a traced process sent over UDP to port 53. The question
 * is kept in wire form (length-prefixed labels) so the kernel side only
 * has to find where the name ends; userspace renders it. */
#define DNS_QNAME_CAP 256

enum dns_query_flags {
	DNS_QUERY_TRUNCATED = 1, /* the name continues past DNS_QNAME_CAP */
	DNS_QUERY_MALFORMED = 2, /* not a well-formed query with a question */
};

struct dns_key {
	__u64 process_start_ns;
	__u64 cgroup_id;
	__u32 pid;
	__u32 pidns;
	__u16 server_port;
	__u16 qtype;      /* valid only when the name ended inside the packet */
	__u16 qname_len;  /* wire bytes stored in qname */
	__u8 family;      /* 2 = AF_INET, 10 = AF_INET6 */
	__u8 flags;       /* enum dns_query_flags */
	__u8 server[16];  /* IPv4 in the first 4 bytes */
	__u8 qname[DNS_QNAME_CAP];
};

struct exit_mem_info {
	__u64 hiwater_rss;
};

enum process_ext_event_type {
	EVENT_TYPE_FILE_DELETE = 10,
	EVENT_TYPE_FILE_RENAME = 11,
	EVENT_TYPE_DIR_CREATE = 12,
	EVENT_TYPE_FILE_TRUNCATE = 13,
	EVENT_TYPE_CHDIR = 14,
	EVENT_TYPE_WRITE = 15,
	EVENT_TYPE_NET_BIND = 20,
	EVENT_TYPE_NET_LISTEN = 21,
	EVENT_TYPE_NET_CONNECT = 22,
	EVENT_TYPE_NET_ACCEPT = 23,
	EVENT_TYPE_DNS_QUERY = 24,
	EVENT_TYPE_PGRP_CHANGE = 30,
	EVENT_TYPE_SESSION_CREATE = 31,
	EVENT_TYPE_SIGNAL_SEND = 32,
	EVENT_TYPE_PROC_FORK = 33,
	EVENT_TYPE_MMAP_SHARED = 40,
	EVENT_TYPE_COW_FAULT = 41,
};

#endif /* __PROCESS_EXT_TYPES_H */
