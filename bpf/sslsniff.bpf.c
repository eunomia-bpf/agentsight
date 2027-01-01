// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
// Copyright (c) 2023 Yusheng Zheng
//
// Based on sslsniff from BCC by Adrian Lopez & Mark Drayton.
// 15-Aug-2023   Yusheng Zheng   Created this.
#include <vmlinux.h>
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>
#include "sslsniff.h"

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, RING_BUFFER_SIZE);
} rb SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, __u64);
} capture_loss SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 10240);
    __type(key, __u32);
    __type(value, size_t*);
} readbytes_ptrs SEC(".maps");

#define MAX_ENTRIES 10240

#define min(x, y)                      \
    ({                                 \
        typeof(x) _min1 = (x);         \
        typeof(y) _min2 = (y);         \
        (void)(&_min1 == &_min2);      \
        _min1 < _min2 ? _min1 : _min2; \
    })

/* bpf_probe_read_user() requires a non-negative bounded size. After unrolled
 * remaining -= copy_size, some 6.6 verifiers (including TencentOS 4) treat the
 * size as signed-unbounded and reject with "R2 min value is negative".
 * Mask + barrier_var forces a fresh register the verifier can prove is in
 * [0, max_n]. 0x7ffff (19 bits) is larger than MAX_BUF_SIZE and the rustls
 * chunk size, so the subsequent clamp is preserved. */
static __always_inline u32 clamp_probe_size(size_t len, u32 max_n)
{
    u32 n = (u32)len;

    n &= 0x7ffff;
    if (n > max_n)
        n = max_n;
    barrier_var(n);
    if (n > max_n)
        n = max_n;
    return n;
}

/* ssl_data per-CPU array removed - ring buffer allocates memory directly */

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, MAX_ENTRIES);
    __type(key, __u32);
    __type(value, __u64);
} start_ns SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, MAX_ENTRIES);
    __type(key, __u32);
    __type(value, __u64);
} bufs SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, MAX_ENTRIES);
    __type(key, __u32);
    __type(value, __u64);
} transport_handles SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, MAX_ENTRIES);
    __type(key, __u32);
    __type(value, __u8);
} tls_libraries SEC(".maps");

const volatile pid_t targ_pid = 0;
const volatile uid_t targ_uid = -1;
#define MAX_RUSTLS_IOVECS 2
#define MAX_GROK_IOVECS 8
#define GROK_MAX_CAPTURE_SIZE (64 * 1024)
#define RUSTLS_COPY_CHUNK_SIZE (16 * 1024)
#define MAX_RUSTLS_CHUNKS_PER_IOV 8

_Static_assert(RUSTLS_COPY_CHUNK_SIZE <= MAX_BUF_SIZE,
               "Rustls copy chunks must fit the event buffer");
_Static_assert(GROK_MAX_CAPTURE_SIZE * 2 <= MAX_BUF_SIZE,
               "Rustls plaintext verifier bounds must fit the event buffer");

struct rustls_iovec {
    const void *base;
    size_t len;
};

/* rustls::msgs::message::OutboundChunks is passed indirectly by the Rust ABI.
 * Multiple { chunks: &[&[u8]], start, end } stores { chunks_ptr, chunk_count,
 * start, end }. Single(&[u8]) uses the null niche of chunks_ptr and stores
 * { 0, data, len }. rustls' own OutboundChunks::copy_to_vec in Codex 0.172
 * reads the chunk array from +0 and the count from +8. */
struct rustls_outbound_chunks {
    const void *chunks;
    __u64 data_or_count;
    size_t start_or_len;
    size_t end;
};

static __always_inline struct probe_SSL_data_t *reserve_event(void)
{
    __u32 key = 0;
    __u64 *failures;
    struct probe_SSL_data_t *data;

    data = bpf_ringbuf_reserve(&rb, sizeof(*data), 0);
    failures = bpf_map_lookup_elem(&capture_loss, &key);
    if (!data) {
        if (failures)
            __sync_fetch_and_add(failures, 1);
        return 0;
    }
    data->ringbuf_reserve_failures = failures ? *failures : 0;
    return data;
}

static __always_inline __u64 current_process_start_ns(void)
{
    struct task_struct *task = (struct task_struct *)bpf_get_current_task();
    struct task_struct *leader = BPF_CORE_READ(task, group_leader);

    /* A TLS connection can move between threads. Use the thread-group
     * leader's start time so every thread in one process emits the same
     * process-instance discriminator. */
    if (!leader)
        leader = task;
    if (bpf_core_field_exists(leader->start_boottime))
        return BPF_CORE_READ(leader, start_boottime);
    return BPF_CORE_READ(leader, start_time);
}

static __always_inline bool trace_allowed(u32 uid, u32 pid)
{
    /* filters */
    if (targ_pid && targ_pid != pid)
        return false;
    if (targ_uid != -1) {
        if (targ_uid != uid) {
            return false;
        }
    }
    return true;
}

static __always_inline void submit_rustls_write(struct probe_SSL_data_t *data,
                                                 u32 pid, u32 tid, u32 uid,
                                                 u64 handle, u64 total,
                                                 u32 copied)
{
    data->timestamp_ns = bpf_ktime_get_ns();
    data->delta_ns = 0;
    data->transport_handle = handle;
    data->process_start_ns = current_process_start_ns();
    data->pid = pid;
    data->tid = tid;
    data->uid = uid;
    data->len = total > (__u32)-1 ? (__u32)-1 : (__u32)total;
    data->buf_size = copied;
    data->buf_filled = copied > 0;
    data->rw = 1;
    data->is_handshake = false;
    data->tls_library = TLS_LIBRARY_RUSTLS;
    data->connection_closed = false;
    bpf_get_current_comm(&data->comm, sizeof(data->comm));
    bpf_ringbuf_submit(data, 0);
}

static __always_inline u32 copy_rustls_iovec(
    struct probe_SSL_data_t *data, const struct rustls_iovec *iovec, u32 copied)
{
    u32 copy_size;
    u32 capacity;
    u32 destination;

    if (iovec->len == 0 || copied >= GROK_MAX_CAPTURE_SIZE)
        return copied;
    capacity = GROK_MAX_CAPTURE_SIZE - copied;
    destination = copied;
    /* Keep independent bounds visible across merged verifier states. */
    barrier_var(destination);
    destination &= GROK_MAX_CAPTURE_SIZE - 1;
    copy_size = clamp_probe_size(iovec->len, GROK_MAX_CAPTURE_SIZE);
    if (copy_size > capacity)
        copy_size = capacity;
    barrier_var(copy_size);
    /* Bound the signed range that the verifier carries into the helper. */
    copy_size &= GROK_MAX_CAPTURE_SIZE * 2 - 1;
    if (copy_size > GROK_MAX_CAPTURE_SIZE)
        copy_size = GROK_MAX_CAPTURE_SIZE;
    if (copy_size == 0)
        return copied;
    if (bpf_probe_read_user(data->buf + destination, copy_size, iovec->base))
        return copied;
    copied += copy_size;
    return copied;
}

SEC("uprobe/rustls_write")
int BPF_UPROBE(probe_rustls_write, void *conn, const void *buf, size_t len)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u32 copied = clamp_probe_size(len, MAX_BUF_SIZE);

    if (!trace_allowed(uid, pid) || !buf || len == 0 || !copied)
        return 0;
    struct probe_SSL_data_t *data = reserve_event();
    if (!data)
        return 0;
    if (bpf_probe_read_user(data->buf, copied, buf)) {
        submit_rustls_write(data, pid, tid, uid, (u64)conn, len, 0);
        return 0;
    }
    submit_rustls_write(data, pid, tid, uid, (u64)conn, len, copied);
    return 0;
}

SEC("uprobe/rustls_write_vectored")
int BPF_UPROBE(probe_rustls_write_vectored, void *conn,
               const struct rustls_iovec *iovecs, size_t iovcnt)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 total = 0;
    u32 copied = 0;

    if (!trace_allowed(uid, pid) || !iovecs || iovcnt == 0)
        return 0;

    struct probe_SSL_data_t *data = reserve_event();
    if (!data)
        return 0;

#pragma unroll
    for (int i = 0; i < MAX_RUSTLS_IOVECS; i++) {
        struct rustls_iovec iovec = {};
        size_t remaining;
        const char *source;

        if ((size_t)i >= iovcnt)
            break;
        if (bpf_probe_read_user(&iovec, sizeof(iovec), &iovecs[i]))
            break;
        total += iovec.len;
        remaining = iovec.len;
        source = iovec.base;
#pragma unroll
        for (int chunk = 0; chunk < MAX_RUSTLS_CHUNKS_PER_IOV; chunk++) {
            u32 copy_size;
            u32 dest;

            if (remaining == 0
                || copied > MAX_BUF_SIZE - RUSTLS_COPY_CHUNK_SIZE)
                break;
            copy_size = clamp_probe_size(remaining, RUSTLS_COPY_CHUNK_SIZE);
            if (copy_size == 0)
                break;
            dest = copied;
            barrier_var(dest);
            dest &= MAX_BUF_SIZE - 1;
            if (bpf_probe_read_user(data->buf + dest, copy_size, source))
                break;
            copied += copy_size;
            source += copy_size;
            remaining -= copy_size;
        }
    }

    if (iovcnt > MAX_RUSTLS_IOVECS && total <= copied)
        total = (__u64)copied + 1;
    submit_rustls_write(data, pid, tid, uid, (u64)conn, total, copied);
    return 0;
}

SEC("uprobe/rustls_buffer_plaintext")
int BPF_UPROBE(probe_rustls_buffer_plaintext, void *state,
               const struct rustls_outbound_chunks *chunks, void *sendable)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    struct rustls_outbound_chunks outbound = {};
    u64 total;
    u64 inspected_total = 0;
    u32 copied = 0;

    if (!trace_allowed(uid, pid) || !chunks)
        return 0;
    if (bpf_probe_read_user(&outbound, sizeof(outbound), chunks))
        return 0;

    if (!outbound.chunks) {
        const void *single = (const void *)outbound.data_or_count;

        total = outbound.start_or_len;
        if (!single || total == 0)
            return 0;
        copied = clamp_probe_size(total, GROK_MAX_CAPTURE_SIZE);
        struct probe_SSL_data_t *data = reserve_event();
        if (!data)
            return 0;
        if (bpf_probe_read_user(data->buf, copied, single)) {
            submit_rustls_write(data, pid, tid, uid, (u64)state, total, 0);
            return 0;
        }
        submit_rustls_write(data, pid, tid, uid, (u64)state, total, copied);
        return 0;
    }

    /* PlaintextSink constructs Multiple with start=0 and end=total length.
     * Skip any other layout instead of risking a shifted capture. */
    if (outbound.data_or_count == 0 || outbound.start_or_len != 0
        || outbound.end == 0)
        return 0;
    total = outbound.end;

    struct probe_SSL_data_t *data = reserve_event();
    if (!data)
        return 0;

#pragma unroll
    for (int i = 0; i < MAX_GROK_IOVECS; i++) {
        struct rustls_iovec iovec = {};

        if ((__u64)i >= outbound.data_or_count)
            break;
        if (bpf_probe_read_user(&iovec, sizeof(iovec),
                                &((const struct rustls_iovec *)outbound.chunks)[i]))
            break;
        if (inspected_total > total || iovec.len > total - inspected_total) {
            copied = 0;
            break;
        }
        inspected_total += iovec.len;
        copied = copy_rustls_iovec(data, &iovec, copied);
    }
    if (copied == 0) {
        submit_rustls_write(data, pid, tid, uid, (u64)state, total, 0);
        return 0;
    }
    submit_rustls_write(data, pid, tid, uid, (u64)state, total, copied);
    return 0;
}

static __always_inline int SSL_rw_enter(void *ssl, void *buf,
                                        u8 tls_library)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 ts = bpf_ktime_get_ns();
    u64 handle = (u64)ssl;

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    /* store arg info for later lookup */
    bpf_map_update_elem(&bufs, &tid, &buf, BPF_ANY);
    bpf_map_update_elem(&start_ns, &tid, &ts, BPF_ANY);
    bpf_map_update_elem(&transport_handles, &tid, &handle, BPF_ANY);
    bpf_map_update_elem(&tls_libraries, &tid, &tls_library, BPF_ANY);
    return 0;
}

SEC("uprobe/openssl_SSL_rw")
int BPF_UPROBE(probe_openssl_SSL_rw_enter, void *ssl, void *buf, int num)
{
    return SSL_rw_enter(ssl, buf, TLS_LIBRARY_OPENSSL);
}

SEC("uprobe/gnutls_SSL_rw")
int BPF_UPROBE(probe_gnutls_SSL_rw_enter, void *ssl, void *buf, int num)
{
    return SSL_rw_enter(ssl, buf, TLS_LIBRARY_GNUTLS);
}

SEC("uprobe/nss_SSL_rw")
int BPF_UPROBE(probe_nss_SSL_rw_enter, void *ssl, void *buf, int num)
{
    return SSL_rw_enter(ssl, buf, TLS_LIBRARY_NSS);
}

SEC("uprobe/boringssl_SSL_rw")
int BPF_UPROBE(probe_boringssl_SSL_rw_enter, void *ssl, void *buf, int num)
{
    return SSL_rw_enter(ssl, buf, TLS_LIBRARY_BORINGSSL);
}

static int SSL_exit(struct pt_regs *ctx, int rw) {
    int ret = 0;
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 ts = bpf_ktime_get_ns();

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    /* store arg info for later lookup */
    u64 *bufp = bpf_map_lookup_elem(&bufs, &tid);
    if (bufp == 0)
        return 0;

    u64 *tsp = bpf_map_lookup_elem(&start_ns, &tid);
    if (!tsp)
        return 0;
    u64 delta_ns = ts - *tsp;

    u64 *handlep = bpf_map_lookup_elem(&transport_handles, &tid);
    u8 *libraryp = bpf_map_lookup_elem(&tls_libraries, &tid);

    int len = PT_REGS_RC(ctx);
    if (len <= 0) { // no data
        bpf_map_delete_elem(&bufs, &tid);
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    /* reserve space in ring buffer */
    struct probe_SSL_data_t *data = reserve_event();
    if (!data) {
        bpf_map_delete_elem(&bufs, &tid);
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    data->timestamp_ns = ts;
    data->delta_ns = delta_ns;
    data->transport_handle = handlep ? *handlep : 0;
    data->process_start_ns = current_process_start_ns();
    data->pid = pid;
    data->tid = tid;
    data->uid = uid;
    data->len = (u32)len;
    data->buf_filled = 0;
    data->buf_size = 0;
    data->rw = rw;
    data->is_handshake = false;
    data->tls_library = libraryp ? *libraryp : TLS_LIBRARY_UNKNOWN;
    data->connection_closed = false;
    u32 buf_copy_size = clamp_probe_size((size_t)len, MAX_BUF_SIZE);

    bpf_get_current_comm(&data->comm, sizeof(data->comm));

    if (bufp != 0)
        ret = bpf_probe_read_user(&data->buf, buf_copy_size, (char *)*bufp);

    bpf_map_delete_elem(&bufs, &tid);
    bpf_map_delete_elem(&start_ns, &tid);
    bpf_map_delete_elem(&transport_handles, &tid);
    bpf_map_delete_elem(&tls_libraries, &tid);

    if (!ret) {
        data->buf_filled = 1;
        data->buf_size = buf_copy_size;
    } else {
        data->buf_filled = 0;
        data->buf_size = 0;
    }

    /* submit to ring buffer */
    bpf_ringbuf_submit(data, 0);
    return 0;
}

SEC("uretprobe/SSL_read")
int BPF_URETPROBE(probe_SSL_read_exit) {
    return (SSL_exit(ctx, 0));
}

SEC("uretprobe/SSL_write")
int BPF_URETPROBE(probe_SSL_write_exit) {
    return (SSL_exit(ctx, 1));
}

static __always_inline int SSL_ex_enter(void *ssl, void *buf,
                                        size_t *readbytes, u8 tls_library)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 ts = bpf_ktime_get_ns();
    u64 handle = (u64)ssl;

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    bpf_map_update_elem(&bufs, &tid, &buf, BPF_ANY);
    bpf_map_update_elem(&start_ns, &tid, &ts, BPF_ANY); 
    bpf_map_update_elem(&transport_handles, &tid, &handle, BPF_ANY);
    bpf_map_update_elem(&tls_libraries, &tid, &tls_library, BPF_ANY);
    
    bpf_map_update_elem(&readbytes_ptrs, &tid, &readbytes, BPF_ANY);

    return 0;
}

SEC("uprobe/openssl_SSL_write_ex")
int BPF_UPROBE(probe_openssl_SSL_write_ex_enter, void *ssl, void *buf,
               size_t num, size_t *readbytes)
{
    return SSL_ex_enter(ssl, buf, readbytes, TLS_LIBRARY_OPENSSL);
}

SEC("uprobe/openssl_SSL_read_ex")
int BPF_UPROBE(probe_openssl_SSL_read_ex_enter, void *ssl, void *buf,
               size_t num, size_t *readbytes)
{
    return SSL_ex_enter(ssl, buf, readbytes, TLS_LIBRARY_OPENSSL);
}

SEC("uprobe/boringssl_SSL_write_ex")
int BPF_UPROBE(probe_boringssl_SSL_write_ex_enter, void *ssl, void *buf,
               size_t num, size_t *readbytes)
{
    return SSL_ex_enter(ssl, buf, readbytes, TLS_LIBRARY_BORINGSSL);
}

SEC("uprobe/boringssl_SSL_read_ex")
int BPF_UPROBE(probe_boringssl_SSL_read_ex_enter, void *ssl, void *buf,
               size_t num, size_t *readbytes)
{
    return SSL_ex_enter(ssl, buf, readbytes, TLS_LIBRARY_BORINGSSL);
}

static int ex_SSL_exit(struct pt_regs *ctx, int rw, int len) {
    int ret = 0;
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 ts = bpf_ktime_get_ns();

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    /* store arg info for later lookup */
    u64 *bufp = bpf_map_lookup_elem(&bufs, &tid);
    if (bufp == 0)
        return 0;

    u64 *tsp = bpf_map_lookup_elem(&start_ns, &tid);
    if (!tsp)
        return 0;
    u64 delta_ns = ts - *tsp;

    u64 *handlep = bpf_map_lookup_elem(&transport_handles, &tid);
    u8 *libraryp = bpf_map_lookup_elem(&tls_libraries, &tid);

    if (len <= 0) { // no data
        bpf_map_delete_elem(&bufs, &tid);
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    /* reserve space in ring buffer */
    struct probe_SSL_data_t *data = reserve_event();
    if (!data) {
        bpf_map_delete_elem(&bufs, &tid);
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    data->timestamp_ns = ts;
    data->delta_ns = delta_ns;
    data->transport_handle = handlep ? *handlep : 0;
    data->process_start_ns = current_process_start_ns();
    data->pid = pid;
    data->tid = tid;
    data->uid = uid;
    data->len = (u32)len;
    data->buf_filled = 0;
    data->buf_size = 0;
    data->rw = rw;
    data->is_handshake = false;
    data->tls_library = libraryp ? *libraryp : TLS_LIBRARY_UNKNOWN;
    data->connection_closed = false;
    
    /* Explicit bounds clamping to satisfy eBPF verifier
     * Use bitmask first to ensure value range, then clamp to actual max */
    u32 buf_copy_size = (u32)len & 0xFFFFF;  /* Mask to 20 bits (1MB-1) */
    if (buf_copy_size > MAX_BUF_SIZE)
        buf_copy_size = MAX_BUF_SIZE;

    bpf_get_current_comm(&data->comm, sizeof(data->comm));

    if (bufp != 0)
        ret = bpf_probe_read_user(&data->buf, buf_copy_size, (char *)*bufp);

    bpf_map_delete_elem(&bufs, &tid);
    bpf_map_delete_elem(&start_ns, &tid);
    bpf_map_delete_elem(&transport_handles, &tid);
    bpf_map_delete_elem(&tls_libraries, &tid);

    if (!ret) {
        data->buf_filled = 1;
        data->buf_size = buf_copy_size;
    } else {
        data->buf_filled = 0;
        data->buf_size = 0;
    }

    /* submit to ring buffer */
    bpf_ringbuf_submit(data, 0);
    
    return 0;
}

SEC("uretprobe/SSL_write_ex")
int BPF_URETPROBE(probe_SSL_write_ex_exit)
{
    u32 tid = (u32)bpf_get_current_pid_tgid();
    size_t **readbytes_ptr = bpf_map_lookup_elem(&readbytes_ptrs, &tid);
    if (!readbytes_ptr)
        return 0;

    size_t written = 0;
    bpf_probe_read_user(&written, sizeof(written), *readbytes_ptr);
    bpf_map_delete_elem(&readbytes_ptrs, &tid);

    int ret = PT_REGS_RC(ctx);
    int len = (ret == 1) ? written : 0;

    return ex_SSL_exit(ctx, 1, len);
}

SEC("uretprobe/SSL_read_ex")
int BPF_URETPROBE(probe_SSL_read_ex_exit)
{
    u32 tid = (u32)bpf_get_current_pid_tgid();
    size_t **readbytes_ptr = bpf_map_lookup_elem(&readbytes_ptrs, &tid);
    if (!readbytes_ptr)
        return 0;

    size_t written = 0;
    bpf_probe_read_user(&written, sizeof(written), *readbytes_ptr);
    bpf_map_delete_elem(&readbytes_ptrs, &tid);

    int ret = PT_REGS_RC(ctx);
    int len = (ret == 1) ? written : 0;

    return ex_SSL_exit(ctx, 0, len);
}

static __always_inline int SSL_do_handshake_enter(void *ssl, u8 tls_library)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u64 ts = bpf_ktime_get_ns();
    u32 uid = bpf_get_current_uid_gid();
    u64 handle = (u64)ssl;

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    /* store arg info for later lookup */
    bpf_map_update_elem(&start_ns, &tid, &ts, BPF_ANY);
    bpf_map_update_elem(&transport_handles, &tid, &handle, BPF_ANY);
    bpf_map_update_elem(&tls_libraries, &tid, &tls_library, BPF_ANY);
    return 0;
}

SEC("uprobe/openssl_do_handshake")
int BPF_UPROBE(probe_openssl_SSL_do_handshake_enter, void *ssl)
{
    return SSL_do_handshake_enter(ssl, TLS_LIBRARY_OPENSSL);
}

SEC("uprobe/boringssl_do_handshake")
int BPF_UPROBE(probe_boringssl_SSL_do_handshake_enter, void *ssl)
{
    return SSL_do_handshake_enter(ssl, TLS_LIBRARY_BORINGSSL);
}

SEC("uretprobe/do_handshake")
int BPF_URETPROBE(probe_SSL_do_handshake_exit) {
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();
    u64 ts = bpf_ktime_get_ns();
    int ret = 0;

    if (!trace_allowed(uid, pid)) {
        return 0;
    }

    u64 *tsp = bpf_map_lookup_elem(&start_ns, &tid);
    if (tsp == 0)
        return 0;

    ret = PT_REGS_RC(ctx);
    if (ret <= 0) { // handshake failed
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    u64 *handlep = bpf_map_lookup_elem(&transport_handles, &tid);
    u8 *libraryp = bpf_map_lookup_elem(&tls_libraries, &tid);

    /* reserve space in ring buffer */
    struct probe_SSL_data_t *data = reserve_event();
    if (!data) {
        bpf_map_delete_elem(&start_ns, &tid);
        bpf_map_delete_elem(&transport_handles, &tid);
        bpf_map_delete_elem(&tls_libraries, &tid);
        return 0;
    }

    data->timestamp_ns = ts;
    data->delta_ns = ts - *tsp;
    data->transport_handle = handlep ? *handlep : 0;
    data->process_start_ns = current_process_start_ns();
    data->pid = pid;
    data->tid = tid;
    data->uid = uid;
    data->len = ret;
    data->buf_filled = 0;
    data->buf_size = 0;
    data->rw = 2;
    data->is_handshake = true;
    data->tls_library = libraryp ? *libraryp : TLS_LIBRARY_UNKNOWN;
    data->connection_closed = false;
    bpf_get_current_comm(&data->comm, sizeof(data->comm));
    bpf_map_delete_elem(&start_ns, &tid);
    bpf_map_delete_elem(&transport_handles, &tid);
    bpf_map_delete_elem(&tls_libraries, &tid);

    /* submit to ring buffer */
    bpf_ringbuf_submit(data, 0);
    return 0;
}

static __always_inline int TLS_close(void *handle, u8 tls_library)
{
    u64 pid_tgid = bpf_get_current_pid_tgid();
    u32 pid = pid_tgid >> 32;
    u32 tid = (u32)pid_tgid;
    u32 uid = bpf_get_current_uid_gid();

    if (!trace_allowed(uid, pid) || !handle)
        return 0;

    struct probe_SSL_data_t *data = reserve_event();
    if (!data)
        return 0;

    data->timestamp_ns = bpf_ktime_get_ns();
    data->delta_ns = 0;
    data->transport_handle = (u64)handle;
    data->process_start_ns = current_process_start_ns();
    data->pid = pid;
    data->tid = tid;
    data->uid = uid;
    data->len = 0;
    data->buf_size = 0;
    data->buf_filled = 0;
    data->rw = 2;
    data->is_handshake = false;
    data->tls_library = tls_library;
    data->connection_closed = true;
    bpf_get_current_comm(&data->comm, sizeof(data->comm));
    bpf_ringbuf_submit(data, 0);
    return 0;
}

SEC("uprobe/openssl_TLS_close")
int BPF_UPROBE(probe_openssl_TLS_close, void *handle)
{
    return TLS_close(handle, TLS_LIBRARY_OPENSSL);
}

SEC("uprobe/boringssl_TLS_close")
int BPF_UPROBE(probe_boringssl_TLS_close, void *handle)
{
    return TLS_close(handle, TLS_LIBRARY_BORINGSSL);
}

SEC("uprobe/gnutls_TLS_close")
int BPF_UPROBE(probe_gnutls_TLS_close, void *handle)
{
    return TLS_close(handle, TLS_LIBRARY_GNUTLS);
}

SEC("uprobe/nss_TLS_close")
int BPF_UPROBE(probe_nss_TLS_close, void *handle)
{
    return TLS_close(handle, TLS_LIBRARY_NSS);
}

char LICENSE[] SEC("license") = "GPL";
