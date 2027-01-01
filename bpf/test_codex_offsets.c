// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "codex_offsets.h"

static int tests_run;
static int tests_failed;

static void check(bool condition, const char *name)
{
	tests_run++;
	if (condition) {
		printf("[PASS] %s\n", name);
	} else {
		printf("[FAIL] %s\n", name);
		tests_failed++;
	}
}

static void add_writev_signature(uint8_t *data, size_t offset,
				 uint8_t first_branch, uint8_t second_branch)
{
	memcpy(data + offset, codex_rustls_writev_prefix,
	       sizeof(codex_rustls_writev_prefix));
	data[offset + 18] = first_branch;
	memcpy(data + offset + 19, codex_rustls_writev_iov,
	       sizeof(codex_rustls_writev_iov));
	data[offset + 27] = second_branch;
	memcpy(data + offset + 28, codex_rustls_writev_copy,
	       sizeof(codex_rustls_writev_copy));
}

static void add_writev_signature_v2(uint8_t *data, size_t offset,
				    uint8_t first_branch, uint8_t second_branch)
{
	memcpy(data + offset, codex_rustls_writev_prefix,
	       sizeof(codex_rustls_writev_prefix));
	data[offset + 18] = first_branch;
	memcpy(data + offset + 19, codex_rustls_writev_iov_v2,
	       sizeof(codex_rustls_writev_iov_v2));
	data[offset + 30] = second_branch;
	memcpy(data + offset + 31, codex_rustls_writev_copy,
	       sizeof(codex_rustls_writev_copy));
}

static char *write_fixture(bool valid)
{
	char template[] = "/tmp/agentsight-codex-offsets-test.XXXXXX";
	uint8_t data[2048] = {};
	int fd = mkstemp(template);

	if (fd < 0)
		return NULL;
	memcpy(data + 32, "codex-cli rustls", sizeof("codex-cli rustls"));
	add_writev_signature(data, 256, 0x24, 0x23);
	if (valid) {
		add_writev_signature_v2(data, 1024, 0x26, 0x22);
		memcpy(data + 1536, codex_rustls_write_prefix,
		       sizeof(codex_rustls_write_prefix));
	} else {
		data[256 + 28] ^= 0xff;
	}
	if (write(fd, data, sizeof(data)) != sizeof(data)) {
		close(fd);
		unlink(template);
		return NULL;
	}
	close(fd);
	return strdup(template);
}

static void test_signature_detection(void)
{
	struct codex_rustls_offsets offsets;
	char *path = write_fixture(true);

	check(path != NULL, "created rustls signature fixture");
	if (!path)
		return;
	check(codex_find_rustls_offsets(path, &offsets),
	      "finds Codex/rustls write_vectored signatures");
	check(offsets.count == 3, "reports every rustls write entrypoint");
	check(offsets.entries[0].offset == 256 && offsets.entries[0].vectored
	      && offsets.entries[1].offset == 1024 && offsets.entries[1].vectored
	      && offsets.entries[2].offset == 1536 && !offsets.entries[2].vectored,
	      "classifies legacy, Codex 0.160, and direct writes");
	check(codex_binary_has_tls_markers(path), "requires Codex and rustls markers");
	unlink(path);
	free(path);

	path = write_fixture(false);
	check(path != NULL, "created invalid signature fixture");
	if (!path)
		return;
	check(!codex_find_rustls_offsets(path, &offsets),
	      "rejects a partial signature match");
	unlink(path);
	free(path);
}

static void test_marker_detection(void)
{
	char template[] = "/tmp/agentsight-codex-marker-test.XXXXXX";
	const char contents[] = "prefix rustls aws-lc suffix";
	int fd = mkstemp(template);

	check(fd >= 0, "created marker fixture");
	if (fd < 0)
		return;
	check(write(fd, contents, sizeof(contents)) == sizeof(contents),
	      "wrote marker fixture");
	close(fd);
	check(!codex_binary_has_tls_markers(template),
	      "rejects TLS markers without a Codex marker");
	unlink(template);
}

static void test_grok_signature_detection(void)
{
	char template[] = "/tmp/agentsight-grok-offset-test.XXXXXX";
	uint8_t data[2048] = {};
	size_t offset = 0;
	int fd = mkstemp(template);

	check(fd >= 0, "created Grok signature fixture");
	if (fd < 0)
		return;
	memcpy(data + 32, "grok-cli rustls", sizeof("grok-cli rustls"));
	memcpy(data + 256, grok_rustls_buffer_plaintext_prefix,
	       sizeof(grok_rustls_buffer_plaintext_prefix));
	memcpy(data + 256 + GROK_RUSTLS_OUTBOUND_TAG_OFFSET,
	       grok_rustls_outbound_tag, sizeof(grok_rustls_outbound_tag));
	memcpy(data + 256 + GROK_RUSTLS_OUTBOUND_RANGE_OFFSET,
	       grok_rustls_outbound_range, sizeof(grok_rustls_outbound_range));
	memcpy(data + 256 + GROK_RUSTLS_OUTBOUND_DATA_OFFSET,
	       grok_rustls_outbound_data, sizeof(grok_rustls_outbound_data));
	check(write(fd, data, sizeof(data)) == sizeof(data),
	      "wrote Grok signature fixture");
	close(fd);

	check(grok_binary_has_tls_markers(template),
	      "requires Grok and rustls markers");
	check(grok_find_rustls_buffer_plaintext_offset(template, &offset)
		      && offset == 256,
	      "finds Grok/rustls buffer_plaintext signature");

	data[256 + GROK_RUSTLS_OUTBOUND_DATA_OFFSET] ^= 0xff;
	fd = open(template, O_WRONLY | O_TRUNC);
	check(fd >= 0, "opened Grok fixture for corruption");
	if (fd >= 0) {
		check(write(fd, data, sizeof(data)) == sizeof(data),
		      "wrote corrupted Grok fixture");
		close(fd);
		check(!grok_find_rustls_buffer_plaintext_offset(template, &offset),
		      "rejects a Grok signature with a changed ABI block");
	}
	unlink(template);
}

static void test_codex_buffer_plaintext_signature(void)
{
	char template[] = "/tmp/agentsight-codex-plaintext-test.XXXXXX";
	uint8_t data[2048] = {};
	size_t offset = 0;
	int fd = mkstemp(template);

	check(fd >= 0, "created Codex buffer_plaintext fixture");
	if (fd < 0)
		return;
	memcpy(data + 32, "codex-cli rustls", sizeof("codex-cli rustls"));
	memcpy(data + 256, codex_rustls_buffer_plaintext_prefix,
	       sizeof(codex_rustls_buffer_plaintext_prefix));
	memcpy(data + 256 + CODEX_RUSTLS_BUFFER_PLAINTEXT_SENTINEL_OFFSET,
	       codex_rustls_buffer_plaintext_sentinel,
	       sizeof(codex_rustls_buffer_plaintext_sentinel));
	check(write(fd, data, sizeof(data)) == sizeof(data),
	      "wrote Codex buffer_plaintext fixture");
	close(fd);

	check(codex_find_rustls_buffer_plaintext_offset(template, &offset)
		      && offset == 256,
	      "finds Codex/rustls buffer_plaintext signature");

	data[256 + CODEX_RUSTLS_BUFFER_PLAINTEXT_SENTINEL_OFFSET] ^= 0xff;
	fd = open(template, O_WRONLY | O_TRUNC);
	check(fd >= 0, "opened Codex plaintext fixture for corruption");
	if (fd >= 0) {
		check(write(fd, data, sizeof(data)) == sizeof(data),
		      "wrote corrupted Codex plaintext fixture");
		close(fd);
		check(!codex_find_rustls_buffer_plaintext_offset(template, &offset),
		      "rejects a Codex signature with a changed sentinel");
	}
	unlink(template);
}

static void test_codex_buffer_plaintext_v2_signature(void)
{
	char template[] = "/tmp/agentsight-codex-v2-offset-test.XXXXXX";
	uint8_t data[2048] = {};
	struct codex_rustls_offsets offsets;
	int fd = mkstemp(template);

	check(fd >= 0, "created Codex buffer_plaintext v2 fixture");
	if (fd < 0)
		return;
	memcpy(data + 32, "codex-cli rustls", sizeof("codex-cli rustls"));
	memcpy(data + 256, codex_rustls_buffer_plaintext_v2_prefix,
	       sizeof(codex_rustls_buffer_plaintext_v2_prefix));
	memcpy(data + 1024, codex_rustls_buffer_plaintext_v2_prefix,
	       sizeof(codex_rustls_buffer_plaintext_v2_prefix));
	check(write(fd, data, sizeof(data)) == sizeof(data),
	      "wrote Codex buffer_plaintext v2 fixture");
	close(fd);

	check(codex_find_rustls_buffer_plaintext_v2_offsets(template, &offsets)
		      && offsets.count == 2
		      && offsets.entries[0].offset == 256
		      && offsets.entries[1].offset == 1024
		      && offsets.entries[0].plaintext
		      && !offsets.entries[0].vectored,
	      "finds every Codex/rustls v2 buffer_plaintext copy");

	/* A changed OutboundChunks load (rsi+0x10 -> rsi+0x20) must not match. */
	data[256 + 36] = 0x20;
	data[1024 + 36] = 0x20;
	fd = open(template, O_WRONLY | O_TRUNC);
	check(fd >= 0, "opened Codex v2 fixture for corruption");
	if (fd >= 0) {
		check(write(fd, data, sizeof(data)) == sizeof(data),
		      "wrote corrupted Codex v2 fixture");
		close(fd);
		check(!codex_find_rustls_buffer_plaintext_v2_offsets(template,
								     &offsets),
		      "rejects a v2 signature with a changed OutboundChunks load");
	}
	unlink(template);
}

/* A minimal ELF64 with .text, .symtab and .strtab naming one function twice
 * (a global and a local alias at the same address, which must yield one
 * offset), plus the cargo source paths a release build embeds in panic
 * locations. */
#define RUSTLS_V0_SYMBOL \
	"_RNvMs_NtCs4b3BHVXdWPH_6rustls12common_stateNtB4_11CommonState16buffer_plaintext"

static char *write_rustls_symbol_fixture(const char *paths, const char *sym_name)
{
	char template[] = "/tmp/agentsight-rustls-symbol-test.XXXXXX";
	uint8_t data[1024] = {};
	Elf64_Ehdr *ehdr = (Elf64_Ehdr *)data;
	Elf64_Shdr *shdrs = (Elf64_Shdr *)(data + 0x200);
	Elf64_Sym *syms = (Elf64_Sym *)(data + 0x140);
	char *strtab = (char *)(data + 0x190);
	int fd;

	if (strlen(paths) >= 0xb0 || strlen(sym_name) >= 0x6e)
		return NULL;
	fd = mkstemp(template);
	if (fd < 0)
		return NULL;
	memcpy(ehdr->e_ident, ELFMAG, SELFMAG);
	ehdr->e_ident[EI_CLASS] = ELFCLASS64;
	ehdr->e_shoff = 0x200;
	ehdr->e_shentsize = sizeof(Elf64_Shdr);
	ehdr->e_shnum = 4;
	memcpy(data + 0x48, paths, strlen(paths));
	shdrs[1] = (Elf64_Shdr) { .sh_type = SHT_PROGBITS,
				  .sh_flags = SHF_ALLOC | SHF_EXECINSTR,
				  .sh_addr = 0x401000, .sh_offset = 0x100,
				  .sh_size = 0x40 };
	shdrs[2] = (Elf64_Shdr) { .sh_type = SHT_SYMTAB, .sh_link = 3,
				  .sh_offset = 0x140, .sh_size = 3 * sizeof(Elf64_Sym),
				  .sh_entsize = sizeof(Elf64_Sym) };
	shdrs[3] = (Elf64_Shdr) { .sh_type = SHT_STRTAB, .sh_offset = 0x190,
				  .sh_size = strlen(sym_name) + 2 };
	memcpy(strtab + 1, sym_name, strlen(sym_name));
	syms[1] = (Elf64_Sym) { .st_name = 1,
				.st_info = ELF64_ST_INFO(STB_GLOBAL, STT_FUNC),
				.st_shndx = 1, .st_value = 0x401010 };
	syms[2] = syms[1];
	syms[2].st_info = ELF64_ST_INFO(STB_LOCAL, STT_FUNC);
	if (write(fd, data, sizeof(data)) != sizeof(data)) {
		close(fd);
		unlink(template);
		return NULL;
	}
	close(fd);
	return strdup(template);
}

/* Number of offsets found, or -1 when the fixture could not be written. A
 * found offset must be the fixture's function, as a plaintext entry. */
static int rustls_symbol_count(const char *paths, const char *sym_name)
{
	struct codex_rustls_offsets offsets;
	char *path = write_rustls_symbol_fixture(paths, sym_name);
	int count = -1;

	if (!path)
		return -1;
	if (rustls_find_buffer_plaintext_symbols(path, &offsets))
		count = (int)offsets.count;
	else
		count = 0;
	for (size_t i = 0; i < offsets.count; i++)
		if (offsets.entries[i].offset != 0x110
		    || !offsets.entries[i].plaintext)
			count = -1;
	unlink(path);
	free(path);
	return count;
}

static void test_rustls_buffer_plaintext_symbol(void)
{
	check(rustls_symbol_count("/rustls-0.23.46/src/conn.rs", RUSTLS_V0_SYMBOL) == 1,
	      "finds rustls 0.23 buffer_plaintext by v0 symbol");
	check(rustls_symbol_count("/rustls-0.23.46/src/conn.rs",
				  "_ZN6rustls12common_state11CommonState16buffer_plaintext17h0123456789abcdefE") == 1,
	      "finds rustls 0.23 buffer_plaintext by legacy symbol");
	check(rustls_symbol_count("/rustls-0.23.46/src/conn.rs",
				  "_ZN6rustls12common_state11CommonState16buffer_plaintext17h0123456789abcdefE.llvm.42") == 1,
	      "finds a legacy symbol with an LLVM suffix");
	check(rustls_symbol_count("/rustls-0.23.46/src/conn.rs",
				   RUSTLS_V0_SYMBOL "0") == 0,
	      "ignores closures inside buffer_plaintext");
	check(rustls_symbol_count("/rustls-0.22.4/src/conn.rs", RUSTLS_V0_SYMBOL) == 0,
	      "rejects rustls 0.22");
	check(rustls_symbol_count("/tokio-rustls-0.23.4/src/lib.rs",
				   RUSTLS_V0_SYMBOL) == 0,
	      "does not take tokio-rustls 0.23 for rustls 0.23");
	check(rustls_symbol_count("/rustls-0.23.46/src/conn.rs /rustls-0.21.12/src/conn.rs",
				   RUSTLS_V0_SYMBOL) == 0,
	      "rejects a binary that also links rustls 0.21");
}

static void test_live_codex_buffer_plaintext(void)
{
	static const char *const paths[] = {
		"/root/.codex/packages/standalone/releases/0.144.5-x86_64-unknown-linux-musl/bin/codex",
		"/root/.codex/packages/standalone/releases/0.151.0-x86_64-unknown-linux-musl/bin/codex",
		"/root/.codex/packages/standalone/releases/0.152.0-x86_64-unknown-linux-musl/bin/codex",
	};
	size_t i;

	for (i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
		size_t offset = 0;
		char name[256];

		if (access(paths[i], R_OK) != 0)
			continue;
		snprintf(name, sizeof(name),
			 "finds buffer_plaintext in installed %s", paths[i]);
		check(codex_find_rustls_buffer_plaintext_offset(paths[i], &offset)
			      && offset != 0,
		      name);
	}
}

static void test_mappable_check(void)
{
	char template[] = "/tmp/agentsight-codex-mappable-test.XXXXXX";
	char *fixture = write_fixture(true);
	int fd = mkstemp(template);

	check(codex_check_mappable("/nonexistent/agentsight/codex") == -ENOENT,
	      "mappable check reports ENOENT for a missing binary");
	check(fd >= 0 && codex_check_mappable(template) == -ENOEXEC,
	      "mappable check rejects an empty file");
	check(fixture && codex_check_mappable(fixture) == 0,
	      "mappable check accepts a readable binary");
	if (fd >= 0) {
		close(fd);
		unlink(template);
	}
	if (fixture) {
		unlink(fixture);
		free(fixture);
	}
}

int main(void)
{
	printf("===== Codex offset tests =====\n");
	test_signature_detection();
	test_marker_detection();
	test_grok_signature_detection();
	test_codex_buffer_plaintext_signature();
	test_codex_buffer_plaintext_v2_signature();
	test_rustls_buffer_plaintext_symbol();
	test_live_codex_buffer_plaintext();
	test_mappable_check();
	printf("Tests passed: %d\n", tests_run - tests_failed);
	printf("Tests failed: %d\n", tests_failed);
	return tests_failed == 0 ? 0 : 1;
}
