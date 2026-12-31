// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
// Codex/rustls plaintext write detection for stripped release binaries.
#ifndef __CODEX_OFFSETS_H
#define __CODEX_OFFSETS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <elf.h>
#include <errno.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>

#define CODEX_MAX_RUSTLS_OFFSETS 64

/* The Codex CLI releases whose x86_64 Linux musl binaries the signatures
 * below were checked against. Named in the error when none of them match. */
#define CODEX_SIGNATURE_RELEASES \
	"0.144.5, 0.151.0, 0.152.0, 0.160.0, 0.164.0, 0.171.0 and 0.172.0"

struct codex_rustls_offset {
	size_t offset;
	bool vectored;
	bool plaintext; /* buffer_plaintext funnel instead of write/write_vectored */
};

struct codex_rustls_offsets {
	struct codex_rustls_offset entries[CODEX_MAX_RUSTLS_OFFSETS];
	size_t count;
};

static const uint8_t codex_rustls_write_prefix[] = {
	0x41, 0x56, 0x53, 0x48, 0x83, 0xec, 0x48, 0x49,
	0x89, 0xfe, 0x48, 0x89, 0x74, 0x24, 0x10, 0x48,
	0x89, 0x54, 0x24, 0x18, 0x48, 0xc7, 0x44, 0x24,
	0x08, 0x00, 0x00, 0x00,
};

/* rustls 0.23 PlaintextSink::write_vectored. Branch displacements differ
 * between compiler releases, so validate the stable blocks around them. */
static const uint8_t codex_rustls_writev_prefix[] = {
	0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41,
	0x54, 0x53, 0x48, 0x83, 0xec, 0x68, 0x48, 0x85,
	0xd2, 0x74,
};
static const uint8_t codex_rustls_writev_iov[] = {
	0x49, 0x89, 0xfe, 0x48, 0x83, 0xfa, 0x01, 0x75,
};
/* Codex CLI 0.160.0 emits an additional saved-register move before the same
 * iovec copy. The second argument remains the iovec pointer in rsi and the
 * third remains its count in rdx, as required by probe_rustls_write_vectored. */
static const uint8_t codex_rustls_writev_iov_v2[] = {
	0x48, 0x89, 0xd3, 0x49, 0x89, 0xff,
	0x48, 0x83, 0xfa, 0x01, 0x75,
};
static const uint8_t codex_rustls_writev_copy[] = {
	0xf3, 0x0f, 0x6f, 0x06, 0xf3, 0x0f, 0x7f, 0x44,
	0x24, 0x10,
};

/*
 * rustls 0.23 CommonState::buffer_plaintext as compiled into Codex
 * 0.144.5 / 0.151.0 / 0.152.0 (musl, rustc != Grok's 1.92 layout).
 * write() is often inlined; this function remains the single plaintext
 * funnel from both write and write_vectored.
 */
static const uint8_t codex_rustls_buffer_plaintext_prefix[] = {
	0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41,
	0x54, 0x53, 0x48, 0x83, 0xec, 0x28, 0x49, 0x89,
	0xd6, 0x48, 0x89, 0xf3, 0x4c, 0x8b, 0xa7, 0x08,
	0x03, 0x00, 0x00,
};
#define CODEX_RUSTLS_BUFFER_PLAINTEXT_SENTINEL_OFFSET 0x1b
static const uint8_t codex_rustls_buffer_plaintext_sentinel[] = {
	0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x80,
};

/*
 * rustls 0.23.46 buffer_plaintext as compiled into Codex CLI 0.164.0 (musl).
 * write() and write_vectored() are fully inlined into their callers there, so
 * the funnel is the only stable hook. It is monomorphized once per connection
 * type, giving several identical copies that differ only in the indirect
 * call target; every copy is validated and hooked. The probe's
 * rustls_outbound_chunks view matches the reads at the top of the function:
 * chunks pointer (0 for Single) at [rsi], Single data or Multiple chunk count
 * at [rsi+8], start_or_len at [rsi+0x10], end at [rsi+0x18]. The prefix
 * therefore covers the prologue through the first branch, which includes all
 * four of those loads.
 */
static const uint8_t codex_rustls_buffer_plaintext_v2_prefix[] = {
	0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41,
	0x54, 0x53, 0x48, 0x83, 0xec, 0x58, 0x48, 0x89,
	0xfb, 0x48, 0x8b, 0x0e, 0x48, 0x8b, 0x46, 0x08,
	0x48, 0x89, 0x44, 0x24, 0x08, 0x4c, 0x8b, 0x76,
	0x18, 0x4c, 0x8b, 0x7e, 0x10, 0x4d, 0x89, 0xf5,
	0x4d, 0x29, 0xfd, 0x48, 0x89, 0x4c, 0x24, 0x10,
	0x48, 0x85, 0xc9, 0x4d, 0x0f, 0x44, 0xef, 0x0f,
	0x84,
};

/* rustls 0.23 CommonState::buffer_plaintext, as emitted by rustc 1.92.
 * This stable prefix is shared by the supported stripped Grok binaries. */
static const uint8_t grok_rustls_buffer_plaintext_prefix[] = {
	0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41,
	0x54, 0x53, 0x48, 0x83, 0xec, 0x68, 0x49, 0x89,
	0xd6, 0x48, 0x89, 0xfd, 0x48, 0x8b, 0x9f, 0x08,
	0x03, 0x00, 0x00, 0x4c, 0x8b, 0xa7, 0x10, 0x03,
	0x00, 0x00, 0x4c, 0x8b, 0xaf, 0x18, 0x03, 0x00,
	0x00, 0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x80,
};

/* Also verify the OutboundChunks fields consumed by the probe: tag/count at
 * +0, data at +8, and the Multiple range at +16/+24. */
#define GROK_RUSTLS_OUTBOUND_TAG_OFFSET 0xd7
#define GROK_RUSTLS_OUTBOUND_RANGE_OFFSET 0xe7
#define GROK_RUSTLS_OUTBOUND_DATA_OFFSET 0x3f1
static const uint8_t grok_rustls_outbound_tag[] = { 0x4c, 0x8b, 0x26 };
static const uint8_t grok_rustls_outbound_range[] = {
	0x4c, 0x8b, 0x7e, 0x10, 0x48, 0x8b, 0x7e, 0x18,
	0x48, 0x89, 0xfb, 0x4c, 0x29, 0xfb, 0x4d, 0x85,
	0xe4, 0x49, 0x0f, 0x44, 0xdf,
};
static const uint8_t grok_rustls_outbound_data[] = {
	0x48, 0x8b, 0x46, 0x08, 0x4d, 0x85, 0xe4, 0x74,
	0x1d, 0x4c, 0x8d, 0x3c, 0x3b,
};

static size_t codex_find_pattern(const uint8_t *data, size_t data_len,
				 const uint8_t *pattern, size_t pattern_len)
{
	size_t offset = 0;

	while (offset + pattern_len <= data_len) {
		const uint8_t *match = memchr(data + offset, pattern[0],
					      data_len - offset - pattern_len + 1);
		if (!match)
			break;
		offset = (size_t)(match - data);
		if (memcmp(match, pattern, pattern_len) == 0)
			return offset;
		offset++;
	}
	return (size_t)-1;
}

static bool codex_add_rustls_offset(struct codex_rustls_offsets *out,
				     size_t offset, bool vectored)
{
	if (out->count == CODEX_MAX_RUSTLS_OFFSETS)
		return false;
	out->entries[out->count++] = (struct codex_rustls_offset) {
		.offset = offset,
		.vectored = vectored,
	};
	return true;
}

/* The finders below return false both when the binary has no matching
 * signature and when it cannot be opened or mapped. Callers use this to tell
 * the two apart: 0 when binary_path opens and maps read-only, -errno
 * otherwise (-ENOEXEC for an empty file). */
static int codex_check_mappable(const char *binary_path)
{
	struct stat st;
	void *data;
	int fd, err;

	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return -errno;
	if (fstat(fd, &st) < 0) {
		err = -errno;
		close(fd);
		return err;
	}
	if (st.st_size <= 0) {
		close(fd);
		return -ENOEXEC;
	}
	data = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
	if (data == MAP_FAILED) {
		err = -errno;
		close(fd);
		return err;
	}
	munmap(data, (size_t)st.st_size);
	close(fd);
	return 0;
}

static bool codex_find_rustls_offsets(const char *binary_path,
				      struct codex_rustls_offsets *out)
{
	struct stat st;
	uint8_t *data;
	size_t search = 0;
	int fd;

	memset(out, 0, sizeof(*out));
	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return false;
	if (fstat(fd, &st) < 0 || st.st_size <= 0) {
		close(fd);
		return false;
	}
	data = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
	if (data == MAP_FAILED) {
		close(fd);
		return false;
	}

	while (search + sizeof(codex_rustls_writev_prefix) <= (size_t)st.st_size) {
		size_t relative = codex_find_pattern(
			data + search, (size_t)st.st_size - search,
			codex_rustls_writev_prefix,
			sizeof(codex_rustls_writev_prefix));
		if (relative == (size_t)-1)
			break;
		size_t offset = search + relative;
		bool old_layout = offset + 28 + sizeof(codex_rustls_writev_copy)
				<= (size_t)st.st_size
			&& memcmp(data + offset + 19, codex_rustls_writev_iov,
				  sizeof(codex_rustls_writev_iov)) == 0
			&& memcmp(data + offset + 28, codex_rustls_writev_copy,
				  sizeof(codex_rustls_writev_copy)) == 0;
		bool new_layout = offset + 31 + sizeof(codex_rustls_writev_copy)
				<= (size_t)st.st_size
			&& memcmp(data + offset + 19, codex_rustls_writev_iov_v2,
				  sizeof(codex_rustls_writev_iov_v2)) == 0
			&& memcmp(data + offset + 31, codex_rustls_writev_copy,
				  sizeof(codex_rustls_writev_copy)) == 0;
		if (old_layout || new_layout) {
			if (!codex_add_rustls_offset(out, offset, true))
				break;
		}
		search = offset + 1;
	}
	search = 0;
	while (search + sizeof(codex_rustls_write_prefix) <= (size_t)st.st_size) {
		size_t relative = codex_find_pattern(
			data + search, (size_t)st.st_size - search,
			codex_rustls_write_prefix, sizeof(codex_rustls_write_prefix));
		if (relative == (size_t)-1)
			break;
		search += relative;
		if (!codex_add_rustls_offset(out, search, false))
			break;
		search++;
	}

	munmap(data, (size_t)st.st_size);
	close(fd);
	return out->count > 0;
}

static bool codex_find_rustls_buffer_plaintext_v2_offsets(
	const char *binary_path, struct codex_rustls_offsets *out)
{
	struct stat st;
	uint8_t *data;
	size_t search = 0;
	int fd;

	memset(out, 0, sizeof(*out));
	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return false;
	if (fstat(fd, &st) < 0 || st.st_size <= 0) {
		close(fd);
		return false;
	}
	data = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
	if (data == MAP_FAILED) {
		close(fd);
		return false;
	}
	while (search + sizeof(codex_rustls_buffer_plaintext_v2_prefix)
	       <= (size_t)st.st_size) {
		size_t relative = codex_find_pattern(
			data + search, (size_t)st.st_size - search,
			codex_rustls_buffer_plaintext_v2_prefix,
			sizeof(codex_rustls_buffer_plaintext_v2_prefix));
		if (relative == (size_t)-1)
			break;
		search += relative;
		if (out->count == CODEX_MAX_RUSTLS_OFFSETS)
			break;
		out->entries[out->count++] = (struct codex_rustls_offset) {
			.offset = search,
			.plaintext = true,
		};
		search++;
	}
	munmap(data, (size_t)st.st_size);
	close(fd);
	return out->count > 0;
}

static bool codex_find_rustls_buffer_plaintext_offset(const char *binary_path,
						       size_t *offset)
{
	struct stat st;
	uint8_t *data;
	size_t found;
	int fd;

	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return false;
	if (fstat(fd, &st) < 0 || st.st_size <= 0) {
		close(fd);
		return false;
	}
	data = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
	if (data == MAP_FAILED) {
		close(fd);
		return false;
	}
	found = codex_find_pattern(data, (size_t)st.st_size,
				   codex_rustls_buffer_plaintext_prefix,
				   sizeof(codex_rustls_buffer_plaintext_prefix));
	if (found == (size_t)-1
	    || found > (size_t)st.st_size
		       - CODEX_RUSTLS_BUFFER_PLAINTEXT_SENTINEL_OFFSET
		       - sizeof(codex_rustls_buffer_plaintext_sentinel)
	    || memcmp(data + found + CODEX_RUSTLS_BUFFER_PLAINTEXT_SENTINEL_OFFSET,
		      codex_rustls_buffer_plaintext_sentinel,
		      sizeof(codex_rustls_buffer_plaintext_sentinel)) != 0)
		found = (size_t)-1;
	munmap(data, (size_t)st.st_size);
	close(fd);
	if (found == (size_t)-1)
		return false;
	*offset = found;
	return true;
}

static bool grok_find_rustls_buffer_plaintext_offset(const char *binary_path,
						      size_t *offset)
{
	struct stat st;
	uint8_t *data;
	size_t found;
	int fd;

	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return false;
	if (fstat(fd, &st) < 0 || st.st_size <= 0) {
		close(fd);
		return false;
	}
	data = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
	if (data == MAP_FAILED) {
		close(fd);
		return false;
	}
	found = codex_find_pattern(data, (size_t)st.st_size,
				   grok_rustls_buffer_plaintext_prefix,
				   sizeof(grok_rustls_buffer_plaintext_prefix));
	if (found == (size_t)-1
	    || (size_t)st.st_size < GROK_RUSTLS_OUTBOUND_DATA_OFFSET
				 + sizeof(grok_rustls_outbound_data)
	    || found > (size_t)st.st_size
		       - sizeof(grok_rustls_outbound_data)
		       - GROK_RUSTLS_OUTBOUND_DATA_OFFSET
	    || memcmp(data + found + GROK_RUSTLS_OUTBOUND_TAG_OFFSET,
		      grok_rustls_outbound_tag,
		      sizeof(grok_rustls_outbound_tag)) != 0
	    || memcmp(data + found + GROK_RUSTLS_OUTBOUND_RANGE_OFFSET,
		      grok_rustls_outbound_range,
		      sizeof(grok_rustls_outbound_range)) != 0
	    || memcmp(data + found + GROK_RUSTLS_OUTBOUND_DATA_OFFSET,
		      grok_rustls_outbound_data,
		      sizeof(grok_rustls_outbound_data)) != 0)
		found = (size_t)-1;
	munmap(data, (size_t)st.st_size);
	close(fd);
	if (found == (size_t)-1)
		return false;
	*offset = found;
	return true;
}

/*
 * Unstripped rustls binaries (goose, for example) name the plaintext funnel
 * in .symtab, so no byte signature is needed. Mangled names carry a per-build
 * crate hash; match the stable path in both v0 and legacy mangling, followed
 * only by a legacy hash and/or an LLVM ".llvm." suffix (closures and shims
 * extend the name instead). Only rustls 0.23
 * passes OutboundChunks by pointer in the second argument, as
 * probe_rustls_buffer_plaintext expects, so a binary whose cargo paths name
 * any other rustls version is rejected. Returns the distinct file offsets of
 * the matches, for uprobe attachment.
 */
static bool rustls_only_v0_23(const uint8_t *data, size_t size)
{
	static const char path[] = "/rustls-0.";
	size_t search = 0;
	bool found = false;

	for (;;) {
		size_t at = codex_find_pattern(data + search, size - search,
					       (const uint8_t *)path,
					       sizeof(path) - 1);
		if (at == (size_t)-1)
			return found;
		search += at + sizeof(path) - 1;
		if (size - search < 3 || memcmp(data + search, "23.", 3) != 0)
			return false;
		found = true;
	}
}

static bool rustls_is_buffer_plaintext_symbol(const char *sym)
{
	static const char name[] = "11CommonState16buffer_plaintext";
	const char *rest;

	if (!strstr(sym, "6rustls") || !(rest = strstr(sym, name)))
		return false;
	rest += sizeof(name) - 1;
	if (strncmp(rest, "17h", 3) == 0 && strlen(rest) >= 20 && rest[19] == 'E')
		rest += 20;
	return *rest == '\0' || strncmp(rest, ".llvm.", 6) == 0;
}

static bool rustls_find_buffer_plaintext_symbols(const char *binary_path,
						 struct codex_rustls_offsets *out)
{
	const Elf64_Ehdr *ehdr;
	const Elf64_Shdr *shdrs;
	struct stat st;
	uint8_t *data;
	size_t size;
	int fd;

	memset(out, 0, sizeof(*out));
	fd = open(binary_path, O_RDONLY);
	if (fd < 0)
		return false;
	if (fstat(fd, &st) < 0 || (size_t)st.st_size < sizeof(Elf64_Ehdr)) {
		close(fd);
		return false;
	}
	size = (size_t)st.st_size;
	data = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
	close(fd);
	if (data == MAP_FAILED)
		return false;
	ehdr = (const Elf64_Ehdr *)data;
	if (memcmp(ehdr->e_ident, ELFMAG, SELFMAG) != 0
	    || ehdr->e_ident[EI_CLASS] != ELFCLASS64
	    || ehdr->e_shentsize != sizeof(Elf64_Shdr)
	    || ehdr->e_shoff > size
	    || ehdr->e_shnum > (size - ehdr->e_shoff) / sizeof(Elf64_Shdr)
	    || !rustls_only_v0_23(data, size))
		goto out;
	shdrs = (const Elf64_Shdr *)(data + ehdr->e_shoff);
	for (size_t s = 0; s < ehdr->e_shnum; s++) {
		const Elf64_Shdr *symtab = &shdrs[s];
		const Elf64_Shdr *strtab;

		if (symtab->sh_type != SHT_SYMTAB || symtab->sh_link >= ehdr->e_shnum
		    || symtab->sh_entsize != sizeof(Elf64_Sym)
		    || symtab->sh_offset > size
		    || symtab->sh_size > size - symtab->sh_offset)
			continue;
		strtab = &shdrs[symtab->sh_link];
		if (strtab->sh_offset > size
		    || strtab->sh_size > size - strtab->sh_offset)
			continue;
		const Elf64_Sym *syms =
			(const Elf64_Sym *)(data + symtab->sh_offset);
		const char *names = (const char *)(data + strtab->sh_offset);

		for (size_t i = 0; i < symtab->sh_size / sizeof(Elf64_Sym); i++) {
			const Elf64_Sym *sym = &syms[i];
			const Elf64_Shdr *text;
			size_t offset;
			bool seen = false;

			if (ELF64_ST_TYPE(sym->st_info) != STT_FUNC
			    || sym->st_shndx == SHN_UNDEF
			    || sym->st_shndx >= ehdr->e_shnum
			    || sym->st_name >= strtab->sh_size
			    || !memchr(names + sym->st_name, '\0',
				       strtab->sh_size - sym->st_name))
				continue;
			if (!rustls_is_buffer_plaintext_symbol(names + sym->st_name))
				continue;
			text = &shdrs[sym->st_shndx];
			if (!(text->sh_flags & SHF_EXECINSTR)
			    || sym->st_value < text->sh_addr
			    || sym->st_value - text->sh_addr >= text->sh_size
			    || text->sh_offset >= size
			    || sym->st_value - text->sh_addr
				       >= size - text->sh_offset)
				continue;
			offset = text->sh_offset + (sym->st_value - text->sh_addr);
			for (size_t j = 0; j < out->count; j++)
				seen |= out->entries[j].offset == offset;
			if (seen)
				continue;
			if (out->count == CODEX_MAX_RUSTLS_OFFSETS) {
				out->count = 0;
				goto out;
			}
			out->entries[out->count++] = (struct codex_rustls_offset) {
				.offset = offset,
				.plaintext = true,
			};
		}
	}
out:
	munmap(data, size);
	return out->count > 0;
}

static bool codex_buf_contains(const uint8_t *buf, size_t len,
			       const char *needle)
{
	size_t needle_len = strlen(needle);

	return needle_len > 0 && len >= needle_len
	       && codex_find_pattern(buf, len, (const uint8_t *)needle,
				     needle_len) != (size_t)-1;
}

static bool binary_has_rustls_markers(const char *binary_path,
				      const char *marker_a,
				      const char *marker_b)
{
	uint8_t buf[8192 + 32];
	bool has_agent = false;
	bool has_rustls = false;
	size_t carry = 0;
	int fd = open(binary_path, O_RDONLY);

	if (fd < 0)
		return false;
	for (;;) {
		ssize_t n = read(fd, buf + carry, 8192);

		if (n < 0) {
			if (errno == EINTR)
				continue;
			break;
		}
		if (n == 0)
			break;
		size_t len = carry + (size_t)n;
		has_agent |= codex_buf_contains(buf, len, marker_a)
			     || (marker_b
				 && codex_buf_contains(buf, len, marker_b));
		has_rustls |= codex_buf_contains(buf, len, "rustls");
		if (has_agent && has_rustls) {
			close(fd);
			return true;
		}
		carry = len < 32 ? len : 32;
		memmove(buf, buf + len - carry, carry);
	}
	close(fd);
	return false;
}

static bool codex_binary_has_tls_markers(const char *binary_path)
{
	return binary_has_rustls_markers(binary_path, "codex-cli",
					 "@openai/codex");
}

static bool grok_binary_has_tls_markers(const char *binary_path)
{
	return binary_has_rustls_markers(binary_path, "grok-cli", NULL);
}

#endif
