#include <windows.h>
#include "../libs/clipboard/src/cliprdr.h"

/* Use the production C typedef; fixed values expose x86 stack argument shifts. */
UINT mdesk_test_clipboard_files_abi(pcHandleClipboardFiles callback)
{
    return callback(7, (size_t)3, (WCHAR **)(UINT_PTR)0x12345678);
}
