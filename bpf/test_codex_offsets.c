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

/* A minimal ELF64 with .text, .symtab and .strtab naming rustls 0.23's
 * buffer_plaintext the way rustc's v0 mangling does in goose 1.61.1. */
static char *write_rustls_symbol_fixture(const char *version)
{
	static const char sym_name[] =
		"_RNvMs_NtCs4b3BHVXdWPH_6rustls12common_stateNtB4_11CommonState16buffer_plaintext";
	char template[] = "/tmp/agentsight-rustls-symbol-test.XXXXXX";
	uint8_t data[1024] = {};
	Elf64_Ehdr *ehdr = (Elf64_Ehdr *)data;
	Elf64_Shdr *shdrs = (Elf64_Shdr *)(data + 0x200);
	Elf64_Sym *syms = (Elf64_Sym *)(data + 0x140);
	char *strtab = (char *)(data + 0x180);
	int fd = mkstemp(template);

	if (fd < 0)
		return NULL;
	memcpy(ehdr->e_ident, ELFMAG, SELFMAG);
	ehdr->e_ident[EI_CLASS] = ELFCLASS64;
	ehdr->e_shoff = 0x200;
	ehdr->e_shentsize = sizeof(Elf64_Shdr);
	ehdr->e_shnum = 4;
	memcpy(data + 0x48, version, strlen(version));
	shdrs[1] = (Elf64_Shdr) { .sh_type = SHT_PROGBITS, .sh_addr = 0x401000,
				  .sh_offset = 0x100, .sh_size = 0x40 };
	shdrs[2] = (Elf64_Shdr) { .sh_type = SHT_SYMTAB, .sh_link = 3,
				  .sh_offset = 0x140, .sh_size = 2 * sizeof(Elf64_Sym),
				  .sh_entsize = sizeof(Elf64_Sym) };
	shdrs[3] = (Elf64_Shdr) { .sh_type = SHT_STRTAB, .sh_offset = 0x180,
				  .sh_size = sizeof(sym_name) + 1 };
	memcpy(strtab + 1, sym_name, sizeof(sym_name));
	syms[1] = (Elf64_Sym) { .st_name = 1,
				.st_info = ELF64_ST_INFO(STB_GLOBAL, STT_FUNC),
				.st_shndx = 1, .st_value = 0x401010 };
	if (write(fd, data, sizeof(data)) != sizeof(data)) {
		close(fd);
		unlink(template);
		return NULL;
	}
	close(fd);
	return strdup(template);
}

static void test_rustls_buffer_plaintext_symbol(void)
{
	struct codex_rustls_offsets offsets;
	char *path = write_rustls_symbol_fixture("rustls-0.23.46");

	check(path && rustls_find_buffer_plaintext_symbols(path, &offsets)
		      && offsets.count == 1 && offsets.entries[0].offset == 0x110
		      && offsets.entries[0].plaintext,
	      "finds rustls 0.23 buffer_plaintext by symbol");
	if (path) {
		unlink(path);
		free(path);
	}
	path = write_rustls_symbol_fixture("rustls-0.22.4");
	check(path && !rustls_find_buffer_plaintext_symbols(path, &offsets),
	      "rejects buffer_plaintext symbols outside rustls 0.23");
	if (path) {
		unlink(path);
		free(path);
	}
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
	printf("Tests passed: %d\n", tests_run - tests_failed);
	printf("Tests failed: %d\n", tests_failed);
	return tests_failed == 0 ? 0 : 1;
}
