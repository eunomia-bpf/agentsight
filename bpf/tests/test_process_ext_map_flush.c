/* SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause) */
/*
 * Unit tests for map_flush.h pure functions:
 *   - event_type_name()
 *   - json_escape()
 *   - print_summary_json()
 *
 * Compiled with -Itests/ so that <bpf/bpf.h> and <bpf/libbpf.h> resolve
 * to minimal stubs in tests/bpf/ rather than the real libbpf headers.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <stdbool.h>
#include <stdint.h>

#ifdef __linux__
#include <linux/types.h>
#else
typedef uint32_t __u32;
typedef uint64_t __u64;
#endif

/* ---- headers under test ----------------------------------------------- */
#include "process.h"
#include "process_ext/types.h"
#include "process_ext/map_flush.h"

/* ---- test harness ------------------------------------------------------ */
#define RESET  "\033[0m"
#define RED    "\033[31m"
#define GREEN  "\033[32m"
#define YELLOW "\033[33m"
#define BLUE   "\033[34m"

static int tests_passed = 0;
static int tests_failed = 0;

static void test_assert(bool condition, const char *test_name)
{
	if (condition) {
		printf("[" GREEN "PASS" RESET "] %s\n", test_name);
		tests_passed++;
	} else {
		printf("[" RED "FAIL" RESET "] %s\n", test_name);
		tests_failed++;
	}
}

/* ======================================================================== */
/* Tests for event_type_name()                                               */
/* ======================================================================== */

static void test_event_type_name_known_types(void)
{
	printf("\n" BLUE "Testing event_type_name() — known types:" RESET "\n");

	test_assert(strcmp(event_type_name(EVENT_TYPE_FILE_DELETE),    "FILE_DELETE")    == 0,
	            "FILE_DELETE(10) -> \"FILE_DELETE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_FILE_RENAME),    "FILE_RENAME")    == 0,
	            "FILE_RENAME(11) -> \"FILE_RENAME\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_DIR_CREATE),     "DIR_CREATE")     == 0,
	            "DIR_CREATE(12) -> \"DIR_CREATE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_FILE_TRUNCATE),  "FILE_TRUNCATE")  == 0,
	            "FILE_TRUNCATE(13) -> \"FILE_TRUNCATE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_CHDIR),          "CHDIR")          == 0,
	            "CHDIR(14) -> \"CHDIR\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_WRITE),          "WRITE")          == 0,
	            "WRITE(15) -> \"WRITE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_NET_BIND),       "NET_BIND")       == 0,
	            "NET_BIND(20) -> \"NET_BIND\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_NET_LISTEN),     "NET_LISTEN")     == 0,
	            "NET_LISTEN(21) -> \"NET_LISTEN\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_NET_CONNECT),    "NET_CONNECT")    == 0,
	            "NET_CONNECT(22) -> \"NET_CONNECT\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_NET_ACCEPT),     "NET_ACCEPT")     == 0,
	            "NET_ACCEPT(23) -> \"NET_ACCEPT\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_PGRP_CHANGE),    "PGRP_CHANGE")    == 0,
	            "PGRP_CHANGE(30) -> \"PGRP_CHANGE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_SESSION_CREATE), "SESSION_CREATE") == 0,
	            "SESSION_CREATE(31) -> \"SESSION_CREATE\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_SIGNAL_SEND),    "SIGNAL_SEND")    == 0,
	            "SIGNAL_SEND(32) -> \"SIGNAL_SEND\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_PROC_FORK),      "PROC_FORK")      == 0,
	            "PROC_FORK(33) -> \"PROC_FORK\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_MMAP_SHARED),    "MMAP_SHARED")    == 0,
	            "MMAP_SHARED(40) -> \"MMAP_SHARED\"");
	test_assert(strcmp(event_type_name(EVENT_TYPE_COW_FAULT),      "COW_FAULT")      == 0,
	            "COW_FAULT(41) -> \"COW_FAULT\"");
}

static void test_event_type_name_unknown(void)
{
	printf("\n" BLUE "Testing event_type_name() — unknown type:" RESET "\n");

	test_assert(strcmp(event_type_name(0),   "UNKNOWN") == 0,
	            "type 0 -> \"UNKNOWN\"");
	test_assert(strcmp(event_type_name(99),  "UNKNOWN") == 0,
	            "type 99 -> \"UNKNOWN\"");
	test_assert(strcmp(event_type_name(255), "UNKNOWN") == 0,
	            "type 255 -> \"UNKNOWN\"");
}

/* ======================================================================== */
/* Tests for json_escape()                                                   */
/* ======================================================================== */

static void test_json_escape_plain_string(void)
{
	printf("\n" BLUE "Testing json_escape() — plain string:" RESET "\n");

	char dst[128];
	json_escape("hello world", dst, sizeof(dst));
	test_assert(strcmp(dst, "hello world") == 0,
	            "plain string passes through unchanged");
}

static void test_json_escape_backslash(void)
{
	printf("\n" BLUE "Testing json_escape() — backslash:" RESET "\n");

	char dst[128];
	json_escape("a\\b", dst, sizeof(dst));
	test_assert(strcmp(dst, "a\\\\b") == 0,
	            "backslash is doubled: a\\b -> a\\\\b");
}

static void test_json_escape_double_quote(void)
{
	printf("\n" BLUE "Testing json_escape() — double quote:" RESET "\n");

	char dst[128];
	json_escape("say \"hi\"", dst, sizeof(dst));
	test_assert(strcmp(dst, "say \\\"hi\\\"") == 0,
	            "double quotes are escaped: \" -> \\\"");
}

static void test_json_escape_newline(void)
{
	printf("\n" BLUE "Testing json_escape() — newline:" RESET "\n");

	char dst[128];
	json_escape("line1\nline2", dst, sizeof(dst));
	test_assert(strcmp(dst, "line1\\nline2") == 0,
	            "newline is escaped: \\n -> \\\\n");
}

static void test_json_escape_tab(void)
{
	printf("\n" BLUE "Testing json_escape() — tab:" RESET "\n");

	char dst[128];
	json_escape("col1\tcol2", dst, sizeof(dst));
	test_assert(strcmp(dst, "col1\\tcol2") == 0,
	            "tab is escaped: \\t -> \\\\t");
}

static void test_json_escape_mixed(void)
{
	printf("\n" BLUE "Testing json_escape() — mixed special chars:" RESET "\n");

	char dst[256];
	/* Input: \  "  newline  tab  plain */
	json_escape("\\\"\n\t!", dst, sizeof(dst));
	test_assert(strcmp(dst, "\\\\\\\"\\n\\t!") == 0,
	            "mixed special characters all escaped correctly");
}

static void test_json_escape_empty_string(void)
{
	printf("\n" BLUE "Testing json_escape() — empty string:" RESET "\n");

	char dst[32] = "sentinel";
	json_escape("", dst, sizeof(dst));
	test_assert(dst[0] == '\0', "empty input produces empty output");
}

static void test_json_escape_invalid_bytes(void)
{
	char dst[128];

	json_escape("\r\b\f\001\177\377", dst, sizeof(dst));
	test_assert(strcmp(dst, "\\r\\b\\f\\u0001\\u007f\\u00ff") == 0,
		    "control characters and invalid bytes are escaped");
	json_escape("a\xe4\xb8\xad\xf0\x9f\x98\x80", dst, sizeof(dst));
	test_assert(strcmp(dst, "a\xe4\xb8\xad\xf0\x9f\x98\x80") == 0,
		    "valid UTF-8 survives in the C locale");
	json_escape("\xc0\x80\xed\xa0\x80\xf4\x90\x80\x80\xe4\xb8",
		    dst, sizeof(dst));
	test_assert(strcmp(dst, "\\u00c0\\u0080\\u00ed\\u00a0\\u0080"
				"\\u00f4\\u0090\\u0080\\u0080\\u00e4\\u00b8") == 0,
		    "overlong, surrogate, out-of-range and truncated UTF-8 escaped");
	json_escape("a\xe4\xb8\xad", dst, 4);
	test_assert(strcmp(dst, "a") == 0, "truncation preserves UTF-8 boundary");
	json_escape("a\001z", dst, 7);
	test_assert(strcmp(dst, "a") == 0, "truncation preserves escape boundary");
	json_escape("\"z", dst, 2);
	test_assert(dst[0] == '\0', "tiny destination stays valid");
	json_escape("a", dst, 1);
	test_assert(dst[0] == '\0', "one-byte destination stays valid");
	dst[0] = 'X';
	json_escape("a", dst, 0);
	test_assert(dst[0] == 'X', "zero-length destination not written");
}

static void test_json_escape_truncation(void)
{
	printf("\n" BLUE "Testing json_escape() — truncation when dst is small:" RESET "\n");

	/* Destination has room for only 4 bytes including NUL. */
	char dst[4];
	json_escape("abcdefgh", dst, sizeof(dst));
	/* Must be NUL-terminated and at most 3 payload chars. */
	test_assert(strlen(dst) <= 3, "output is bounded by dst_size");
	test_assert(memchr(dst, '\0', sizeof(dst)) != NULL,
	            "output is NUL-terminated");
}

/* ======================================================================== */
/* Tests for print_summary_json()                                             */
/* ======================================================================== */

/*
 * Capture stdout by redirecting to a pipe, call print_summary_json(), then
 * read back the output.  Returns the number of bytes read (0 on error).
 */
static int capture_print_summary_json(const struct agg_key *key,
				      const struct agg_value *val,
				      char *buf, size_t buf_size)
{
	int pipefd[2];
	if (pipe(pipefd) != 0)
		return -1;

	fflush(stdout);
	int saved_stdout = dup(STDOUT_FILENO);
	if (saved_stdout < 0) {
		close(pipefd[0]);
		close(pipefd[1]);
		return -1;
	}

	if (dup2(pipefd[1], STDOUT_FILENO) < 0) {
		close(saved_stdout);
		close(pipefd[0]);
		close(pipefd[1]);
		return -1;
	}
	close(pipefd[1]);

	print_summary_json(key, val);
	fflush(stdout);

	/* Restore stdout */
	dup2(saved_stdout, STDOUT_FILENO);
	close(saved_stdout);

	/* Read captured output */
	ssize_t n = read(pipefd[0], buf, buf_size - 1);
	close(pipefd[0]);
	if (n < 0)
		return -1;
	buf[n] = '\0';
	return (int)n;
}

static void test_print_summary_json_basic_fields(void)
{
	printf("\n" BLUE "Testing print_summary_json() — basic JSON fields:" RESET "\n");

	struct agg_key key;
	struct agg_value val;

	memset(&key, 0, sizeof(key));
	memset(&val, 0, sizeof(val));

	key.cgroup_id = 9876543210ULL;
	key.pidns = 4026532345U;
	key.pid        = 1234;
	key.event_type = EVENT_TYPE_FILE_DELETE;
	strncpy(key.detail, "/tmp/foo.txt", DETAIL_LEN - 1);

	val.last_ts      = 9876543210ULL;
	val.count        = 7;
	val.total_bytes  = 0; /* not printed when 0 */
	strncpy(val.comm, "myproc", TASK_COMM_LEN - 1);

	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));

	test_assert(n > 0, "print_summary_json produced non-empty output");
	printf("  Output: %s", buf);

	/* Required fields */
	test_assert(strstr(buf, "\"timestamp\":9876543210") != NULL,
	            "output contains correct timestamp");
	test_assert(strstr(buf, "\"event\":\"SUMMARY\"") != NULL,
	            "output contains event:SUMMARY");
	test_assert(strstr(buf, "\"comm\":\"myproc\"") != NULL,
	            "output contains correct comm");
	test_assert(strstr(buf, "\"pid\":1234") != NULL,
	            "output contains correct pid");
	test_assert(strstr(buf, "\"type\":\"FILE_DELETE\"") != NULL,
	            "output contains correct type");
	test_assert(strstr(buf, "\"detail\":\"/tmp/foo.txt\"") != NULL,
	            "output contains correct detail");
	test_assert(strstr(buf, "\"count\":7") != NULL,
	            "output contains correct count");

	test_assert(strstr(buf, "\"cgroup_id\":9876543210") != NULL, "kernel cgroup id survives JSON output");
	test_assert(strstr(buf, "\"pidns\":4026532345") != NULL, "PID namespace survives JSON output");
}

static void test_network_summary_endpoint_fields(void)
{
	struct agg_key key = {0};
	struct agg_value val = {0};
	char buf[1024];
	key.pid = 42;
	key.process_start_ns = 123456;
	val.count = 1;
	val.last_ts = 789;
	strncpy(val.comm, "agent", TASK_COMM_LEN - 1);

	key.event_type = EVENT_TYPE_NET_LISTEN;
	strncpy(key.detail, "127.0.0.1:8080", DETAIL_LEN - 1);
	capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(strstr(buf, "\"process_start_ns\":123456") != NULL,
		    "network summary includes process instance");
	test_assert(strstr(buf, "\"local_endpoint\":\"127.0.0.1:8080\"") != NULL,
		    "listener summary has local endpoint");

	key.event_type = EVENT_TYPE_NET_ACCEPT;
	strncpy(key.detail, "127.0.0.1:54321", DETAIL_LEN - 1);
	strncpy(key.local_endpoint, "127.0.0.1:8080", DETAIL_LEN - 1);
	capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(strstr(buf, "\"local_endpoint\":\"127.0.0.1:8080\"") != NULL,
		    "accept summary has local endpoint");
	test_assert(strstr(buf, "\"peer_endpoint\":\"127.0.0.1:54321\"") != NULL,
		    "accept summary has peer endpoint");
}

static void test_print_summary_json_optional_total_bytes(void)
{
	printf("\n" BLUE "Testing print_summary_json() — optional total_bytes field:" RESET "\n");

	struct agg_key key;
	struct agg_value val;

	memset(&key, 0, sizeof(key));
	memset(&val, 0, sizeof(val));

	key.pid        = 1;
	key.event_type = EVENT_TYPE_WRITE;
	val.last_ts    = 1ULL;
	val.count      = 1;
	val.total_bytes = 0; /* should be absent */
	strncpy(val.comm, "a", TASK_COMM_LEN - 1);

	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty (zero total_bytes)");
	test_assert(strstr(buf, "\"total_bytes\"") == NULL,
	            "total_bytes absent when 0");

	/* Now set total_bytes > 0 */
	val.total_bytes = 4096;
	n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty (non-zero total_bytes)");
	test_assert(strstr(buf, "\"total_bytes\":4096") != NULL,
	            "total_bytes present when non-zero");
}

static void test_print_summary_json_network_fields(void)
{
	struct agg_key key = {.pid = 42, .event_type = EVENT_TYPE_NET_BIND,
		.port = 54321, .protocol = 17};
	struct agg_value val = {.last_ts = 1, .count = 1};
	strcpy(key.detail, "127.0.0.1:54321");
	strcpy(val.comm, "python");
	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0 && strstr(buf, "\"protocol\":\"udp\",\"port\":54321"),
	            "datagram bind includes protocol and assigned port");
	key.protocol = 0;
	n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0 && !strstr(buf, "\"protocol\"") &&
	            strstr(buf, "\"port\":54321") &&
	            strstr(buf, "\"address\":\"127.0.0.1\""),
	            "bind summary carries requested port and address without protocol");
}

static void test_print_summary_json_optional_extra(void)
{
	printf("\n" BLUE "Testing print_summary_json() — optional extra field:" RESET "\n");

	struct agg_key key;
	struct agg_value val;

	memset(&key, 0, sizeof(key));
	memset(&val, 0, sizeof(val));

	key.pid        = 1;
	key.event_type = EVENT_TYPE_FILE_RENAME;
	val.last_ts    = 1ULL;
	val.count      = 1;
	strncpy(val.comm, "mv", TASK_COMM_LEN - 1);
	val.extra[0] = '\0'; /* empty — should be absent */

	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty (empty extra)");
	test_assert(strstr(buf, "\"extra\"") == NULL,
	            "extra absent when empty");

	/* Set a non-empty extra */
	strncpy(val.extra, "/new/name.txt", MAX_FILENAME_LEN - 1);
	n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty (non-empty extra)");
	test_assert(strstr(buf, "\"extra\":\"/new/name.txt\"") != NULL,
	            "extra present when non-empty");
}

static void test_print_summary_json_escaped_fields(void)
{
	printf("\n" BLUE "Testing print_summary_json() — escaped special characters:" RESET "\n");

	struct agg_key key;
	struct agg_value val;

	memset(&key, 0, sizeof(key));
	memset(&val, 0, sizeof(val));

	key.pid        = 1;
	key.event_type = EVENT_TYPE_WRITE;
	/* detail with double-quote */
	strncpy(key.detail, "path/with\"quote", DETAIL_LEN - 1);
	val.last_ts    = 1ULL;
	val.count      = 1;
	/* comm with backslash */
	strncpy(val.comm, "a\\b", TASK_COMM_LEN - 1);

	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty");
	printf("  Output: %s", buf);

	test_assert(strstr(buf, "\\\"quote") != NULL,
	            "double-quote in detail is escaped");
	test_assert(strstr(buf, "a\\\\b") != NULL,
	            "backslash in comm is escaped");
}

static void test_print_summary_json_newline_terminated(void)
{
	printf("\n" BLUE "Testing print_summary_json() — output ends with newline:" RESET "\n");

	struct agg_key key;
	struct agg_value val;

	memset(&key, 0, sizeof(key));
	memset(&val, 0, sizeof(val));
	key.pid        = 1;
	key.event_type = EVENT_TYPE_CHDIR;
	val.last_ts    = 1ULL;
	val.count      = 1;
	strncpy(val.comm, "sh", TASK_COMM_LEN - 1);

	char buf[1024];
	int n = capture_print_summary_json(&key, &val, buf, sizeof(buf));
	test_assert(n > 0, "output is non-empty");
	test_assert(buf[n - 1] == '\n', "output ends with newline");
}

/* ======================================================================== */
/* Summary                                                                   */
/* ======================================================================== */

static void print_test_summary(void)
{
	printf("\n" YELLOW "===== Test Summary =====" RESET "\n");
	printf("Tests passed: " GREEN "%d" RESET "\n", tests_passed);
	printf("Tests failed: " RED   "%d" RESET "\n", tests_failed);
	printf("Total tests:  %d\n", tests_passed + tests_failed);
	if (tests_failed == 0)
		printf(GREEN "All tests passed!" RESET "\n");
	else
		printf(RED "Some tests failed!" RESET "\n");
}

/* ---- flush_agg_map(): deletion must not disturb the sweep cursor -------- */

/*
 * Regression for a sweep that deleted each entry as it printed it and then
 * passed the now-deleted key back as the cursor. A hash map may resume from a
 * removed element and skip the rest, which is how the filesystem SUMMARY
 * assertion came to see one event type where it expected four.
 *
 * The fake below models that: the cursor is resolved by position, so a key
 * that has been deleted still resumes from its slot and the entries after it
 * survive. A sweep that deletes while walking therefore reports fewer entries
 * than it visited.
 */
#define FAKE_MAX 160
static struct agg_key fake_keys[FAKE_MAX];
static struct agg_value fake_vals[FAKE_MAX];
static int fake_live[FAKE_MAX];
static int fake_count;

static int fake_keys_equal(const struct agg_key *a, const struct agg_key *b)
{
	return a->pid == b->pid && a->event_type == b->event_type &&
	       memcmp(a->detail, b->detail, sizeof(a->detail)) == 0;
}

static int fake_slot_of(const struct agg_key *key)
{
	for (int i = 0; i < fake_count; i++)
		if (fake_keys_equal(&fake_keys[i], key))
			return i;
	return -1;
}

static int fake_next_key(int fd, const void *key, void *next_key)
{
	(void)fd;
	int start = 0;
	if (key) {
		static const struct agg_key zero_key;
		if (!fake_keys_equal((const struct agg_key *)key, &zero_key)) {
			int slot = fake_slot_of((const struct agg_key *)key);
			/*
			 * A deleted cursor no longer names a slot, so the kernel's
			 * resume point is lost: model that by restarting at the
			 * beginning, which re-visits earlier buckets and, for a sweep
			 * that also deletes them, ends early.
			 */
			if (slot < 0) {
				start = 0;
			} else if (!fake_live[slot]) {
				/* The cursor names an entry that was just deleted:
				 * the map resumes past its neighbour, which is the
				 * skip a delete-while-walking sweep suffers. */
				start = slot + 2;
			} else {
				start = slot + 1;
			}
		}
	}
	for (int i = start; i < fake_count; i++) {
		if (fake_live[i]) {
			memcpy(next_key, &fake_keys[i], sizeof(struct agg_key));
			return 0;
		}
	}
	return -1;
}

static int fake_lookup(int fd, const void *key, void *value)
{
	(void)fd;
	int idx = fake_slot_of((const struct agg_key *)key);
	if (idx < 0 || !fake_live[idx])
		return -1;
	memcpy(value, &fake_vals[idx], sizeof(struct agg_value));
	return 0;
}

static int fake_delete(int fd, const void *key)
{
	(void)fd;
	int idx = fake_slot_of((const struct agg_key *)key);
	if (idx < 0 || !fake_live[idx])
		return -1;
	fake_live[idx] = 0;
	return 0;
}

static void test_flush_agg_map_reports_every_entry(void)
{
	printf("\n" BLUE "Testing flush_agg_map() — every live entry is reported:" RESET "\n");

	const int n = 5;
	fake_count = n;
	for (int i = 0; i < n; i++) {
		memset(&fake_keys[i], 0, sizeof(fake_keys[i]));
		memset(&fake_vals[i], 0, sizeof(fake_vals[i]));
		fake_keys[i].pid = 100 + i;
		fake_keys[i].event_type = EVENT_TYPE_DIR_CREATE + i;
		snprintf(fake_keys[i].detail, DETAIL_LEN, "dir%d", i);
		fake_vals[i].count = 1;
		fake_vals[i].last_ts = 1;
		strncpy(fake_vals[i].comm, "t", TASK_COMM_LEN - 1);
		fake_live[i] = 1;
	}

	bpf_map_get_next_key_hook = fake_next_key;
	bpf_map_lookup_elem_hook  = fake_lookup;
	bpf_map_delete_elem_hook  = fake_delete;

	int pipefd[2];
	test_assert(pipe(pipefd) == 0, "created capture pipe");
	fflush(stdout);
	int saved_stdout = dup(STDOUT_FILENO);
	test_assert(saved_stdout >= 0, "duplicated stdout");
	test_assert(dup2(pipefd[1], STDOUT_FILENO) >= 0, "redirected stdout");
	close(pipefd[1]);

	flush_agg_map(42);
	fflush(stdout);

	test_assert(dup2(saved_stdout, STDOUT_FILENO) >= 0, "restored stdout");
	close(saved_stdout);

	int lines = 0;
	{
		char buf[65536];
		ssize_t got = read(pipefd[0], buf, sizeof(buf) - 1);
		if (got > 0) {
			buf[got] = '\0';
			for (char *q = buf; (q = strstr(q, "\"event\":\"SUMMARY\"")); q++)
				lines++;
		}
	}
	close(pipefd[0]);

	test_assert(lines == n, "flush_agg_map reports every live entry");

	int remaining = 0;
	for (int i = 0; i < n; i++)
		remaining += fake_live[i];
	test_assert(remaining == 0, "flush_agg_map deletes every reported entry");

	bpf_map_get_next_key_hook = NULL;
	bpf_map_lookup_elem_hook  = NULL;
	bpf_map_delete_elem_hook  = NULL;
}

/*
 * The live map holds up to 16384 entries while one pass collects at most
 * FLUSH_BATCH keys. More entries than one batch are therefore the case where
 * a single pass reports an entry without deleting it, and the next flush
 * prints its aggregate a second time.
 */
static void test_flush_agg_map_drains_more_than_one_batch(void)
{
	printf("\n" BLUE "Testing flush_agg_map() — more entries than one batch:" RESET "\n");

	const int n = 150;
	fake_count = n;
	for (int i = 0; i < n; i++) {
		memset(&fake_keys[i], 0, sizeof(fake_keys[i]));
		memset(&fake_vals[i], 0, sizeof(fake_vals[i]));
		fake_keys[i].pid = 200 + i;
		fake_keys[i].event_type = EVENT_TYPE_DIR_CREATE;
		snprintf(fake_keys[i].detail, DETAIL_LEN, "d%d", i);
		fake_vals[i].count = 1;
		fake_vals[i].last_ts = 1;
		strncpy(fake_vals[i].comm, "t", TASK_COMM_LEN - 1);
		fake_live[i] = 1;
	}

	bpf_map_get_next_key_hook = fake_next_key;
	bpf_map_lookup_elem_hook  = fake_lookup;
	bpf_map_delete_elem_hook  = fake_delete;

	int pipefd[2];
	test_assert(pipe(pipefd) == 0, "created capture pipe");
	fflush(stdout);
	int saved_stdout = dup(STDOUT_FILENO);
	test_assert(saved_stdout >= 0, "duplicated stdout");
	test_assert(dup2(pipefd[1], STDOUT_FILENO) >= 0, "redirected stdout");
	close(pipefd[1]);

	flush_agg_map(42);
	fflush(stdout);

	test_assert(dup2(saved_stdout, STDOUT_FILENO) >= 0, "restored stdout");
	close(saved_stdout);

	int lines = 0;
	{
		static char buf[1 << 20];
		ssize_t got = read(pipefd[0], buf, sizeof(buf) - 1);
		if (got > 0) {
			buf[got] = '\0';
			for (char *q = buf; (q = strstr(q, "\"event\":\"SUMMARY\"")); q++)
				lines++;
		}
	}
	close(pipefd[0]);

	test_assert(lines == n, "flush_agg_map reports every entry across batches");

	int remaining = 0;
	for (int i = 0; i < n; i++)
		remaining += fake_live[i];
	test_assert(remaining == 0, "flush_agg_map empties the map across batches");

	bpf_map_get_next_key_hook = NULL;
	bpf_map_lookup_elem_hook  = NULL;
	bpf_map_delete_elem_hook  = NULL;
}

/* ======================================================================== */
/* Tests for DNS question rendering                                          */
/* ======================================================================== */

static void test_dns_render_qname(void)
{
	char out[1100];

	printf("\n" BLUE "Testing dns_render_qname():" RESET "\n");

	const uint8_t full[] = "\x0e" "7b22656d61696c" "\x01" "x" "\x07" "example" "\x00";
	dns_render_qname(full, sizeof(full) - 1, out, sizeof(out));
	test_assert(strcmp(out, "7b22656d61696c.x.example.") == 0, "complete name ends with the root dot");

	const uint8_t root[] = { 0 };
	dns_render_qname(root, 1, out, sizeof(out));
	test_assert(strcmp(out, ".") == 0, "root name renders as \".\"");

	const uint8_t cut[] = "\x03" "abc" "\x07" "exa";
	dns_render_qname(cut, sizeof(cut) - 1, out, sizeof(out));
	test_assert(strcmp(out, "abc.exa") == 0, "cut-off label has no trailing dot");

	const uint8_t odd[] = "\x05" "a.b\\\x01" "\x00";
	dns_render_qname(odd, sizeof(odd) - 1, out, sizeof(out));
	test_assert(strcmp(out, "a\\.b\\\\\\001.") == 0, "dot, backslash and control bytes are escaped");

	const uint8_t pointer[] = "\x03" "abc" "\xc0\x0c";
	dns_render_qname(pointer, sizeof(pointer) - 1, out, sizeof(out));
	test_assert(strcmp(out, "abc.") == 0, "rendering stops at a compression pointer");

	char small[6];
	dns_render_qname(full, sizeof(full) - 1, small, sizeof(small));
	test_assert(strlen(small) == 5, "output buffer bound is respected");
}

static void test_dns_qtype_name(void)
{
	char buf[16];

	printf("\n" BLUE "Testing dns_qtype_name():" RESET "\n");
	test_assert(strcmp(dns_qtype_name(1, buf, sizeof(buf)), "A") == 0, "1 -> A");
	test_assert(strcmp(dns_qtype_name(28, buf, sizeof(buf)), "AAAA") == 0, "28 -> AAAA");
	test_assert(strcmp(dns_qtype_name(65, buf, sizeof(buf)), "HTTPS") == 0, "65 -> HTTPS");
	test_assert(strcmp(dns_qtype_name(4242, buf, sizeof(buf)), "TYPE4242") == 0,
		    "unknown type uses the RFC 3597 form");
}

static int capture_dns_summary(const struct dns_key *key, const struct agg_value *val,
			       char *buf, size_t buf_size)
{
	int pipefd[2];
	if (pipe(pipefd) != 0)
		return -1;
	fflush(stdout);
	int saved = dup(STDOUT_FILENO);
	dup2(pipefd[1], STDOUT_FILENO);
	close(pipefd[1]);
	print_dns_summary_json(key, val);
	fflush(stdout);
	dup2(saved, STDOUT_FILENO);
	close(saved);
	ssize_t n = read(pipefd[0], buf, buf_size - 1);
	close(pipefd[0]);
	if (n < 0)
		return -1;
	buf[n] = '\0';
	return (int)n;
}

static void test_print_dns_summary_json(void)
{
	struct dns_key key = {0};
	struct agg_value val = {0};
	char buf[4096];
	const uint8_t name[] = "\x01" "q" "\x07" "example" "\x00";

	printf("\n" BLUE "Testing print_dns_summary_json():" RESET "\n");

	key.pid = 1234;
	key.family = 2;
	key.server_port = 53;
	key.server[0] = 10; key.server[3] = 2;
	key.qtype = 1;
	memcpy(key.qname, name, sizeof(name) - 1);
	key.qname_len = sizeof(name) - 1;
	val.count = 3;
	val.first_ts = 100;
	val.last_ts = 200;
	strcpy(val.comm, "node");

	capture_dns_summary(&key, &val, buf, sizeof(buf));
	test_assert(strstr(buf, "\"type\":\"DNS_QUERY\"") != NULL, "type is DNS_QUERY");
	test_assert(strstr(buf, "\"server\":\"10.0.0.2:53\"") != NULL, "IPv4 server endpoint");
	test_assert(strstr(buf, "\"qname\":\"q.example.\"") != NULL, "qname rendered");
	test_assert(strstr(buf, "\"detail\":\"q.example.\"") != NULL, "detail carries the qname");
	test_assert(strstr(buf, "\"qtype\":\"A\"") != NULL, "qtype rendered");
	test_assert(strstr(buf, "\"count\":3") != NULL, "aggregate count");
	test_assert(strstr(buf, "\"protocol\":\"udp\"") != NULL, "protocol udp");
	test_assert(strstr(buf, "\"truncated\":false,\"malformed\":false}") != NULL, "flags false");

	memset(key.server, 0, sizeof(key.server));
	key.family = 10;
	key.server[15] = 1;
	key.flags = DNS_QUERY_TRUNCATED;
	capture_dns_summary(&key, &val, buf, sizeof(buf));
	test_assert(strstr(buf, "\"server\":\"[::1]:53\"") != NULL, "IPv6 server endpoint");
	test_assert(strstr(buf, "\"qtype\"") == NULL, "no qtype for a truncated name");
	test_assert(strstr(buf, "\"truncated\":true") != NULL, "truncated flag");

	key.flags = DNS_QUERY_MALFORMED;
	key.qtype = 0;
	key.qname_len = 0;
	capture_dns_summary(&key, &val, buf, sizeof(buf));
	test_assert(strstr(buf, "\"qtype\"") == NULL && strstr(buf, "\"malformed\":true") != NULL,
		    "malformed without a question has no qtype");
	test_assert(buf[0] != '\0' && buf[strlen(buf) - 1] == '\n', "newline terminated");
}

int main(void)
{
	printf(BLUE "===== map_flush.h Test Suite =====" RESET "\n");
	printf("Testing functions from process_ext/map_flush.h\n");

	/* event_type_name */
	test_event_type_name_known_types();
	test_event_type_name_unknown();

	/* json_escape */
	test_json_escape_plain_string();
	test_json_escape_backslash();
	test_json_escape_double_quote();
	test_json_escape_newline();
	test_json_escape_tab();
	test_json_escape_mixed();
	test_json_escape_empty_string();
	test_json_escape_truncation();
	test_json_escape_invalid_bytes();

	/* print_summary_json */
	test_print_summary_json_basic_fields();
	test_network_summary_endpoint_fields();
	test_print_summary_json_optional_total_bytes();
	test_print_summary_json_network_fields();
	test_print_summary_json_optional_extra();
	test_print_summary_json_escaped_fields();
	test_print_summary_json_newline_terminated();

	/* DNS questions */
	test_dns_render_qname();
	test_dns_qtype_name();
	test_print_dns_summary_json();

	/* flush_agg_map */
	test_flush_agg_map_reports_every_entry();
	test_flush_agg_map_drains_more_than_one_batch();

	print_test_summary();
	return (tests_failed > 0) ? 1 : 0;
}

