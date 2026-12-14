/*
 * Seedbox: take the boot archive's pages as the ramfs root's pages.
 * apply.py inserts this into init/initramfs.c before do_copy; it uses that
 * file's unpacker state (victim, wfile, wfile_pos, csum_present).
 *
 * The boot archive starts the data of each large regular file on a page
 * (seedbox-machine application.rs). Each whole page of such a file becomes
 * the file's page where it lies in the initrd, instead of being copied into a
 * new page: the state a write leaves a new page in (simple_write_begin,
 * simple_write_end), with free_reserved_page's bookkeeping for the page. The
 * file's tail, unaligned files and everything else are written as before.
 * Pages no file took are freed as before, without the 0xcc fill.
 *
 * Both helpers are inlined into their __init callers and add no symbol, and
 * the one new string is init data: init text and data lie after kernel text
 * and read-only data, so no address the running kernel uses moves. (kallsyms
 * lists init symbols too: a new function name would grow it.)
 */
#include <linux/initrd.h>
#include <linux/pagemap.h>

static int __initdata do_retain_initrd;

/* Make the initrd page at victim page wfile_pos of wfile, or change nothing. */
static __always_inline bool seedbox_adopt(void)
{
	struct address_space *mapping = file_inode(wfile)->i_mapping;
	unsigned long at = (unsigned long)victim;
	struct folio *folio;
	struct page *page;

	/*
	 * Only an uncompressed initrd's own memory, freed after the unpack
	 * (not kept for /sys/firmware/initrd or zeroed for a crash kernel),
	 * into a ramfs file, with no checksum to accumulate.
	 */
	if (IS_ENABLED(CONFIG_CRASH_RESERVE) || do_retain_initrd ||
	    csum_present || mapping->a_ops != &ram_aops ||
	    offset_in_page(at) || offset_in_page(wfile_pos) ||
	    at < initrd_start || at + PAGE_SIZE > initrd_end)
		return false;
	page = virt_to_page(victim);
	if (!PageReserved(page))
		return false;
	folio = page_folio(page);
	ClearPageReserved(page);
	init_page_count(page);
	if (filemap_add_folio(mapping, folio, wfile_pos >> PAGE_SHIFT,
			      mapping_gfp_mask(mapping))) {
		SetPageReserved(page);
		return false;
	}
	adjust_managed_page_count(page, 1);
	folio_mark_uptodate(folio);
	folio_mark_dirty(folio);
	folio_unlock(folio);
	folio_put(folio);
	return true;
}

/* Free the initrd pages no file took, unfilled, as free_reserved_area would. */
static __always_inline void seedbox_free_initrd(unsigned long start,
						unsigned long end)
{
	/*
	 * free_reserved_area's message. Its format lives in init data: a new
	 * literal (the linker does not share it with page_alloc.c's) would move
	 * the string literals after it in read-only data. Not const, so the
	 * compiler cannot make it a literal again.
	 */
	static char __initdata message[] = KERN_INFO "Freeing %s memory: %ldK\n";
	unsigned long at, pages = 0;

	for (at = PAGE_ALIGN(start); at < (end & PAGE_MASK); at += PAGE_SIZE) {
		struct page *page = virt_to_page((void *)at);

		if (PageReserved(page)) {
			free_reserved_page(page);
			pages++;
		}
	}
	if (pages)
		printk(message, "initrd", pages << (PAGE_SHIFT - 10));
}

