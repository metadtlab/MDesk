// to-do: TOO MANY compilation warnings. Fix them.

/**
 * FreeRDP: A Remote Desktop Protocol Implementation
 * Windows Clipboard Redirection
 *
 * Copyright 2012 Jason Champion
 * Copyright 2014 Marc-Andre Moreau <marcandre.moreau@gmail.com>
 * Copyright 2015 Thincast Technologies GmbH
 * Copyright 2015 DI (FH) Martin Haimberger <martin.haimberger@thincast.com>
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#define CINTERFACE
#define COBJMACROS

#include <stddef.h>
#include <stdarg.h>
#include <stdio.h>

#include <ole2.h>
#include <shlobj.h>
#include <windows.h>
#include <winuser.h>
#include <tchar.h>

#include <strsafe.h>

#include <windef.h>

#include "../cliprdr.h"

#define CLIPRDR_SVC_CHANNEL_NAME "cliprdr"
#define MDESK_FILE_ORIGIN L"MDesk.ClipboardFile.Origin.v1"

/* Maximum number of clipboard streams accepted from a remote peer. */
#define WF_CLIPRDR_MAX_STREAMS 16384
/* Windows registered formats use 0xC000..0xFFFF and 255-character atom names. */
#define WF_CLIPRDR_MAX_FORMATS 0x4000u
#define WF_CLIPRDR_MAX_FORMAT_NAME_WCHARS 255u
#define WF_CLIPRDR_MAX_FORMAT_NAME_UTF8_BYTES (WF_CLIPRDR_MAX_FORMAT_NAME_WCHARS * 4u)

static BOOL wf_cliprdr_bounded_strlen(const char *value, size_t max_len, size_t *len)
{
	size_t i;
	if (!value || !len)
		return FALSE;
	for (i = 0; i <= max_len; i++)
	{
		if (value[i] == '\0')
		{
			*len = i;
			return TRUE;
		}
	}
	return FALSE;
}

/* Rust adapter keeps file contents in a bounded, connection-scoped stream. */
extern UINT64 mdesk_clipboard_remote_generation(UINT32 connID);
extern HANDLE mdesk_clipboard_open_file_for_read(const WCHAR *path);
extern HANDLE mdesk_clipboard_find_first_file(const WCHAR *path, WIN32_FIND_DATAW *data);
extern int mdesk_clipboard_stream_read(UINT32 connID, UINT64 generation, UINT32 index,
    UINT64 size, UINT64 offset, void *output, UINT32 requested, UINT32 *read, UINT64 *token);
extern void mdesk_clipboard_stream_release(UINT32 connID, UINT64 token);
extern void mdesk_clipboard_source_snapshot(UINT32 sequence, UINT32 count, WCHAR **paths);
extern HANDLE mdesk_clipboard_descriptors(UINT32 connID, UINT64 generation, UINT32 format, SIZE_T *size);
extern void mdesk_clipboard_trace(const char *message);
extern int mdesk_clipboard_run_source_request(CliprdrClientContext *context);

/* Native diagnostics must reach the file logger in release builds too.
 * Keep paths/content out of the trace and preserve the caller's Win32 error. */
static void cliprdr_trace(UINT32 connID, const char *stage, const char *fmt, ...)
{
	DWORD saved_error = GetLastError();
	DWORD owner_pid = 0, opener_pid = 0;
	HWND owner = GetClipboardOwner();
	HWND opener = GetOpenClipboardWindow();
	char detail[512], message[896];
	va_list args;
	GetWindowThreadProcessId(owner, &owner_pid);
	GetWindowThreadProcessId(opener, &opener_pid);
	va_start(args, fmt);
	vsnprintf(detail, sizeof(detail), fmt, args);
	va_end(args);
	detail[sizeof(detail) - 1] = '\0';
	snprintf(message, sizeof(message),
		"stage=%s conn=%u tid=%lu seq=%lu owner_pid=%lu opener_pid=%lu win32_error=%lu %s",
		stage, connID, GetCurrentThreadId(), GetClipboardSequenceNumber(),
		owner_pid, opener_pid, saved_error, detail);
	message[sizeof(message) - 1] = '\0';
	mdesk_clipboard_trace(message);
	SetLastError(saved_error);
}
typedef struct { UINT32 connID; UINT64 generation; UINT32 descriptorFormat; } FILE_OBJECT_REQUEST;

/*
 * Explorer commonly reads remote clipboard files in 256 KiB chunks. A remote
 * round trip for every read severely limits throughput on relay connections.
 * Keep the read-ahead response small enough that Explorer is not blocked for
 * several seconds on a slow relay, and adapt it to the observed response time.
 * This does not change the clipboard wire protocol.
 */
#define WF_CLIPRDR_READ_AHEAD_INITIAL_SIZE (512U * 1024U)
#define WF_CLIPRDR_READ_AHEAD_MAX_SIZE (1024U * 1024U)
#define WF_CLIPRDR_READ_AHEAD_FAST_MS 250ULL
#define WF_CLIPRDR_READ_AHEAD_SLOW_MS 750ULL

/*
 * Current Windows SDK import libraries forward CoTaskMemAlloc/Free to
 * combase.dll, which is unavailable on Windows 7. Resolve the documented
 * ole32.dll exports at runtime to keep the executable loadable on Win7.
 */
static HMODULE wf_cliprdr_get_ole32(void)
{
	static HMODULE module = NULL;

	if (!module)
		module = GetModuleHandleW(L"ole32.dll");
	if (!module)
		module = LoadLibraryW(L"ole32.dll");

	return module;
}

static void *wf_cliprdr_co_task_mem_alloc(SIZE_T size)
{
	typedef LPVOID(WINAPI * CoTaskMemAllocFn)(SIZE_T);
	HMODULE module = wf_cliprdr_get_ole32();
	CoTaskMemAllocFn alloc_fn;

	if (!module)
		return NULL;

	alloc_fn = (CoTaskMemAllocFn)GetProcAddress(module, "CoTaskMemAlloc");
	return alloc_fn ? alloc_fn(size) : NULL;
}

static void wf_cliprdr_co_task_mem_free(void *memory)
{
	typedef VOID(WINAPI * CoTaskMemFreeFn)(LPVOID);
	HMODULE module;
	CoTaskMemFreeFn free_fn;

	if (!memory)
		return;

	module = wf_cliprdr_get_ole32();
	if (!module)
		return;

	free_fn = (CoTaskMemFreeFn)GetProcAddress(module, "CoTaskMemFree");
	if (free_fn)
		free_fn(memory);
}

static BOOL wf_cliprdr_file_group_descriptor_size_valid(SIZE_T size, UINT count)
{
	SIZE_T header_size = offsetof(FILEGROUPDESCRIPTORW, fgd);
	SIZE_T descriptors_size;

	if (count == 0 || count > WF_CLIPRDR_MAX_STREAMS)
		return FALSE;

	if (size < header_size)
		return FALSE;

	if ((SIZE_T)count > (((SIZE_T)-1) - header_size) / sizeof(FILEDESCRIPTORW))
		return FALSE;

	descriptors_size = header_size + (SIZE_T)count * sizeof(FILEDESCRIPTORW);
	return size >= descriptors_size;
}

/**
 * Clipboard Formats
 */
#define CB_FORMAT_HTML 0xD010
#define CB_FORMAT_PNG 0xD011
#define CB_FORMAT_JPEG 0xD012
#define CB_FORMAT_GIF 0xD013
#define CB_FORMAT_TEXTURILIST 0xD014
#define CB_FORMAT_GNOMECOPIEDFILES 0xD015
#define CB_FORMAT_MATECOPIEDFILES 0xD016

/* CLIPRDR_HEADER.msgType */
#define CB_MONITOR_READY 0x0001
#define CB_FORMAT_LIST 0x0002
#define CB_FORMAT_LIST_RESPONSE 0x0003
#define CB_FORMAT_DATA_REQUEST 0x0004
#define CB_FORMAT_DATA_RESPONSE 0x0005
#define CB_TEMP_DIRECTORY 0x0006
#define CB_CLIP_CAPS 0x0007
#define CB_FILECONTENTS_REQUEST 0x0008
#define CB_FILECONTENTS_RESPONSE 0x0009
#define CB_LOCK_CLIPDATA 0x000A
#define CB_UNLOCK_CLIPDATA 0x000B

/* CLIPRDR_HEADER.msgFlags */
#define CB_RESPONSE_OK 0x0001
#define CB_RESPONSE_FAIL 0x0002
#define CB_ASCII_NAMES 0x0004

/* CLIPRDR_CAPS_SET.capabilitySetType */
#define CB_CAPSTYPE_GENERAL 0x0001

/* CLIPRDR_GENERAL_CAPABILITY.lengthCapability */
#define CB_CAPSTYPE_GENERAL_LEN 12

/* CLIPRDR_GENERAL_CAPABILITY.version */
#define CB_CAPS_VERSION_1 0x00000001
#define CB_CAPS_VERSION_2 0x00000002

/* CLIPRDR_GENERAL_CAPABILITY.generalFlags */
#define CB_USE_LONG_FORMAT_NAMES 0x00000002
#define CB_STREAM_FILECLIP_ENABLED 0x00000004
#define CB_FILECLIP_NO_FILE_PATHS 0x00000008
#define CB_CAN_LOCK_CLIPDATA 0x00000010
#define CB_HUGE_FILE_SUPPORT_ENABLED 0x00000020

/* File Contents Request Flags */
#define FILECONTENTS_SIZE 0x00000001
#define FILECONTENTS_RANGE 0x00000002

/* Special Clipboard Response Formats */

struct _CLIPRDR_MFPICT
{
	UINT32 mappingMode;
	UINT32 xExt;
	UINT32 yExt;
	UINT32 metaFileSize;
	BYTE *metaFileData;
};
typedef struct _CLIPRDR_MFPICT CLIPRDR_MFPICT;

struct _FORMAT_IDS
{
	UINT32 connID;
	UINT32 size;
	UINT32 *formats;
};
typedef struct _FORMAT_IDS FORMAT_IDS;

/* File Contents Request Flags */
#define FILECONTENTS_SIZE 0x00000001
#define FILECONTENTS_RANGE 0x00000002

#define CHANNEL_RC_OK 0
#define CHANNEL_RC_ALREADY_INITIALIZED 1
#define CHANNEL_RC_NOT_INITIALIZED 2
#define CHANNEL_RC_ALREADY_CONNECTED 3
#define CHANNEL_RC_NOT_CONNECTED 4
#define CHANNEL_RC_TOO_MANY_CHANNELS 5
#define CHANNEL_RC_BAD_CHANNEL 6
#define CHANNEL_RC_BAD_CHANNEL_HANDLE 7
#define CHANNEL_RC_NO_BUFFER 8
#define CHANNEL_RC_BAD_INIT_HANDLE 9
#define CHANNEL_RC_NOT_OPEN 10
#define CHANNEL_RC_BAD_PROC 11
#define CHANNEL_RC_NO_MEMORY 12
#define CHANNEL_RC_UNKNOWN_CHANNEL_NAME 13
#define CHANNEL_RC_ALREADY_OPEN 14
#define CHANNEL_RC_NOT_IN_VIRTUALCHANNELENTRY 15
#define CHANNEL_RC_NULL_DATA 16
#define CHANNEL_RC_ZERO_LENGTH 17
#define CHANNEL_RC_INVALID_INSTANCE 18
#define CHANNEL_RC_UNSUPPORTED_VERSION 19
#define CHANNEL_RC_INITIALIZATION_ERROR 20

#define TAG "windows"

#ifdef WITH_DEBUG_CLIPRDR
#define DEBUG_CLIPRDR(fmt, ...)                                                                  \
	fprintf(stderr, "DEBUG %s[%d] %s() " fmt "\n", __FILE__, __LINE__, __func__, ##__VA_ARGS__); \
	fflush(stderr)
#else
#define DEBUG_CLIPRDR(fmt, ...) \
	do                          \
	{                           \
	} while (0)
#endif

typedef BOOL(WINAPI *fnAddClipboardFormatListener)(HWND hwnd);
typedef BOOL(WINAPI *fnRemoveClipboardFormatListener)(HWND hwnd);
typedef BOOL(WINAPI *fnGetUpdatedClipboardFormats)(PUINT lpuiFormats, UINT cFormats,
												   PUINT pcFormatsOut);

struct format_mapping
{
	UINT32 remote_format_id;
	UINT32 local_format_id;
	WCHAR *name;
};
typedef struct format_mapping formatMapping;

struct _CliprdrEnumFORMATETC
{
	IEnumFORMATETC iEnumFORMATETC;

	LONG m_lRefCount;
	LONG m_nIndex;
	LONG m_nNumFormats;
	FORMATETC *m_pFormatEtc;
};
typedef struct _CliprdrEnumFORMATETC CliprdrEnumFORMATETC;

struct _CliprdrStream
{
	IStream iStream;

	LONG m_lRefCount;
	ULONG m_lIndex;
	ULARGE_INTEGER m_lSize;
	ULARGE_INTEGER m_lOffset;
	FILEDESCRIPTORW m_Dsc;
	void *m_pData;
	UINT32 m_connID;
	BYTE *m_readAheadData;
	UINT64 m_generation;
	UINT64 m_streamToken;
	ULONG m_readAheadSize;
	ULONG m_readAheadOffset;
	ULONG m_readAheadRequestSize;
	ULARGE_INTEGER m_readAheadStart;
};
typedef struct _CliprdrStream CliprdrStream;

struct _CliprdrDataObject
{
	IDataObject iDataObject;

	LONG m_lRefCount;
	FORMATETC *m_pFormatEtc;
	STGMEDIUM *m_pStgMedium;
	ULONG m_nNumFormats;
	ULONG m_nStreams;
	IStream **m_pStream;
	void *m_pData;
	DWORD m_processID;
	UINT32 m_connID;
	UINT64 m_generation;
	UINT32 m_descriptorFormat;
};
typedef struct _CliprdrDataObject CliprdrDataObject;

struct wf_clipboard
{
	// wfContext* wfc;
	// rdpChannels* channels;
	CliprdrClientContext *context;

	BOOL sync;
	UINT32 capabilities;

	// This flag is not really needed,
	// but we can use it to double confirm that files can only be pasted after `Ctrl+C`.
	// Not sure `is_file_descriptor_from_remote()` is engough to check all cases on all Windows.
	BOOL copied;

	size_t map_size;
	size_t map_capacity;
	formatMapping *format_mappings;

	UINT32 requestedFormatId;

	HWND hwnd;
	HANDLE hmem;
	SIZE_T hmem_data_len;
	HANDLE thread;
	HANDLE formatDataRespEvent;
	BOOL formatDataRespReceived;

	LPDATAOBJECT data_obj;
	HANDLE data_obj_mutex;

	ULONG req_fsize;
	char *req_fdata;
	HANDLE req_fevent;
	HANDLE req_fmutex;
	BOOL req_f_received;
	SRWLOCK req_response_lock;
	UINT32 req_serial, req_conn, req_limit;
	BOOL req_waiting;

	size_t nFiles;
	size_t file_array_size;
	WCHAR **file_names;
	size_t first_file_index;
	FILEDESCRIPTORW **fileDescriptor;
	/* Source objects/cursors are used only on the clipboard STA. */
	BOOL source_busy;
	DWORD source_sequence;
	LPSTREAM source_stream;
	STGMEDIUM source_medium;
	UINT32 source_stream_id, source_stream_conn, source_stream_index;
	UINT64 source_stream_offset;

	BOOL legacyApi;
	HMODULE hUser32;
	HWND hWndNextViewer;
	fnAddClipboardFormatListener AddClipboardFormatListener;
	fnRemoveClipboardFormatListener RemoveClipboardFormatListener;
	fnGetUpdatedClipboardFormats GetUpdatedClipboardFormats;
};
typedef struct wf_clipboard wfClipboard;

#define WM_CLIPRDR_MESSAGE (WM_USER + 156)
#define OLE_SETCLIPBOARD 1
#define DELAYED_RENDERING 2
#define SOURCE_REQUEST 3
#define OLE_EMPTYCLIPBOARD 4

BOOL wf_cliprdr_init(wfClipboard *clipboard, CliprdrClientContext *cliprdr);
BOOL wf_cliprdr_uninit(wfClipboard *clipboard, CliprdrClientContext *cliprdr);
BOOL wf_do_empty_cliprdr(wfClipboard *clipboard);

static BOOL wf_create_file_obj(FILE_OBJECT_REQUEST *request, wfClipboard *clipboard, IDataObject **ppDataObject);
static void wf_destroy_file_obj(IDataObject *instance);
static UINT32 get_remote_format_id(wfClipboard *clipboard, UINT32 local_format);
static UINT cliprdr_send_data_request(UINT32 connID, wfClipboard *clipboard, UINT32 format);
static UINT cliprdr_send_lock(wfClipboard *clipboard);
static UINT cliprdr_send_unlock(wfClipboard *clipboard);
static UINT cliprdr_send_request_filecontents(wfClipboard *clipboard, UINT32 connID, const void *streamid,
											  ULONG index, UINT32 flag, DWORD positionhigh,
											  DWORD positionlow, ULONG request, BYTE **responseData,
											  ULONG *responseSize);

static BOOL is_file_descriptor_from_remote();
static BOOL is_set_by_instance(wfClipboard *clipboard);
static BOOL is_mdesk_file_clipboard(wfClipboard *clipboard);
static void clear_source_stream(wfClipboard *clipboard);

/* Forward declaration of global clipboard instance, defined at end of file */
extern wfClipboard clipboard;

static void CliprdrDataObject_Delete(CliprdrDataObject *instance);

static CliprdrEnumFORMATETC *CliprdrEnumFORMATETC_New(ULONG nFormats, FORMATETC *pFormatEtc);
static void CliprdrEnumFORMATETC_Delete(CliprdrEnumFORMATETC *instance);

static void CliprdrStream_Delete(CliprdrStream *instance);

static BOOL try_open_clipboard(HWND hwnd)
{
	size_t x;
	for (x = 0; x < 10; x++)
	{
		if (OpenClipboard(hwnd))
			return TRUE;
		Sleep(10);
	}
	return FALSE;
}

/**
 * IStream
 */

static HRESULT STDMETHODCALLTYPE CliprdrStream_QueryInterface(IStream *This, REFIID riid,
															  void **ppvObject)
{
	if (ppvObject == NULL)
		return E_INVALIDARG;

	if (IsEqualIID(riid, &IID_IStream) || IsEqualIID(riid, &IID_IUnknown))
	{
		IStream_AddRef(This);
		*ppvObject = This;
		return S_OK;
	}
	else
	{
		*ppvObject = 0;
		return E_NOINTERFACE;
	}
}

static ULONG STDMETHODCALLTYPE CliprdrStream_AddRef(IStream *This)
{
	CliprdrStream *instance = (CliprdrStream *)This;

	if (!instance)
		return 0;

	return InterlockedIncrement(&instance->m_lRefCount);
}

static ULONG STDMETHODCALLTYPE CliprdrStream_Release(IStream *This)
{
	LONG count;
	CliprdrStream *instance = (CliprdrStream *)This;

	if (!instance)
		return 0;

	count = InterlockedDecrement(&instance->m_lRefCount);

	if (count == 0)
	{
		CliprdrStream_Delete(instance);
		return 0;
	}
	else
	{
		return count;
	}
}

static void CliprdrStream_ClearReadAhead(CliprdrStream *instance)
{
	if (!instance)
		return;

	if (instance->m_readAheadData)
	{
		free(instance->m_readAheadData);
		instance->m_readAheadData = NULL;
	}

	instance->m_readAheadSize = 0;
	instance->m_readAheadOffset = 0;
	instance->m_readAheadStart.QuadPart = 0;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Read(IStream *This, void *pv, ULONG cb,
													ULONG *pcbRead)
{
	UINT ret;
	CliprdrStream *instance = (CliprdrStream *)This;
	wfClipboard *clipboard;

	if (!pcbRead || !instance || (!pv && cb > 0))
		return E_INVALIDARG;

	clipboard = (wfClipboard *)instance->m_pData;
	*pcbRead = 0;

	if (cb == 0)
		return S_OK;

	if (instance->m_lOffset.QuadPart >= instance->m_lSize.QuadPart)
		return S_FALSE;

	if (instance->m_generation != 0)
	{
		int result = mdesk_clipboard_stream_read(instance->m_connID, instance->m_generation,
			instance->m_lIndex, instance->m_lSize.QuadPart, instance->m_lOffset.QuadPart,
			pv, cb, pcbRead, &instance->m_streamToken);
		if (result != 0)
			return E_FAIL;
		instance->m_lOffset.QuadPart += *pcbRead;
		return *pcbRead == cb ? S_OK : S_FALSE;
	}

	while (*pcbRead < cb && instance->m_lOffset.QuadPart < instance->m_lSize.QuadPart)
	{
		ULONG available = 0;
		ULONG requested;
		ULONG nextRequestSize;
		ULONGLONG remaining;
		ULONGLONG requestStarted;
		ULONGLONG requestElapsed;
		BYTE *responseData = NULL;
		ULONG responseSize = 0;

		if (instance->m_readAheadData &&
			instance->m_lOffset.QuadPart >= instance->m_readAheadStart.QuadPart &&
			instance->m_lOffset.QuadPart - instance->m_readAheadStart.QuadPart <
				instance->m_readAheadSize)
		{
			ULONGLONG cachedOffset =
				instance->m_lOffset.QuadPart - instance->m_readAheadStart.QuadPart;
			instance->m_readAheadOffset = (ULONG)cachedOffset;
			available = instance->m_readAheadSize - instance->m_readAheadOffset;
		}
		else
		{
			CliprdrStream_ClearReadAhead(instance);
		}

		if (available > 0)
		{
			ULONG wanted = cb - *pcbRead;
			ULONG copied = available < wanted ? available : wanted;
			CopyMemory((BYTE *)pv + *pcbRead,
					   instance->m_readAheadData + instance->m_readAheadOffset, copied);
			instance->m_readAheadOffset += copied;
			instance->m_lOffset.QuadPart += copied;
			*pcbRead += copied;

			if (instance->m_readAheadOffset == instance->m_readAheadSize)
				CliprdrStream_ClearReadAhead(instance);
			continue;
		}

		remaining = instance->m_lSize.QuadPart - instance->m_lOffset.QuadPart;
		nextRequestSize = instance->m_readAheadRequestSize;
		if (nextRequestSize == 0)
			nextRequestSize = WF_CLIPRDR_READ_AHEAD_INITIAL_SIZE;
		if (nextRequestSize < cb)
			nextRequestSize = cb;
		if (nextRequestSize > WF_CLIPRDR_READ_AHEAD_MAX_SIZE &&
			cb <= WF_CLIPRDR_READ_AHEAD_MAX_SIZE)
			nextRequestSize = WF_CLIPRDR_READ_AHEAD_MAX_SIZE;
		requested = remaining < nextRequestSize ? (ULONG)remaining : nextRequestSize;
		requestStarted = GetTickCount64();
		ret = cliprdr_send_request_filecontents(
			clipboard, instance->m_connID, (void *)This, instance->m_lIndex,
			FILECONTENTS_RANGE, instance->m_lOffset.HighPart, instance->m_lOffset.LowPart,
			requested, &responseData, &responseSize);
		requestElapsed = GetTickCount64() - requestStarted;

		if (ret != CHANNEL_RC_OK)
		{
			if (responseData)
				free(responseData);
			return E_FAIL;
		}

		if (!responseData || responseSize == 0)
		{
			if (responseData)
				free(responseData);
			break;
		}

		if (responseSize > requested)
		{
			free(responseData);
			return E_FAIL;
		}

		/*
		 * A large synchronous response delays Explorer's first visible progress.
		 * Grow only on fast links and fall back to Explorer's own request size on
		 * slow links. This keeps latency bounded while still removing round trips
		 * where the connection can actually sustain a larger window.
		 */
		if (responseSize == requested)
		{
			if (requestElapsed >= WF_CLIPRDR_READ_AHEAD_SLOW_MS && nextRequestSize > cb)
			{
				nextRequestSize /= 2;
				if (nextRequestSize < cb)
					nextRequestSize = cb;
			}
			else if (requestElapsed <= WF_CLIPRDR_READ_AHEAD_FAST_MS &&
					 nextRequestSize < WF_CLIPRDR_READ_AHEAD_MAX_SIZE)
			{
				if (nextRequestSize > WF_CLIPRDR_READ_AHEAD_MAX_SIZE / 2)
					nextRequestSize = WF_CLIPRDR_READ_AHEAD_MAX_SIZE;
				else
					nextRequestSize *= 2;
			}
		}
		instance->m_readAheadRequestSize = nextRequestSize;

		instance->m_readAheadData = responseData;
		instance->m_readAheadSize = responseSize;
		instance->m_readAheadOffset = 0;
		instance->m_readAheadStart.QuadPart = instance->m_lOffset.QuadPart;
	}

	return *pcbRead == cb ? S_OK : S_FALSE;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Write(IStream *This, const void *pv, ULONG cb,
													 ULONG *pcbWritten)
{
	(void)This;
	(void)pv;
	(void)cb;
	(void)pcbWritten;
	return STG_E_ACCESSDENIED;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Seek(IStream *This, LARGE_INTEGER dlibMove,
													DWORD dwOrigin, ULARGE_INTEGER *plibNewPosition)
{
	LONGLONG move;
	ULONGLONG base;
	ULONGLONG newoffset;
	CliprdrStream *instance = (CliprdrStream *)This;

	if (!instance)
		return E_INVALIDARG;

	switch (dwOrigin)
	{
	case STREAM_SEEK_SET:
		base = 0;
		break;

	case STREAM_SEEK_CUR:
		base = instance->m_lOffset.QuadPart;
		break;

	case STREAM_SEEK_END:
		base = instance->m_lSize.QuadPart;
		break;

	default:
		return E_INVALIDARG;
	}

	move = dlibMove.QuadPart;
	if (move < 0)
	{
		ULONGLONG magnitude = (ULONGLONG)(-(move + 1)) + 1;
		if (magnitude > base)
			return E_FAIL;
		newoffset = base - magnitude;
	}
	else
	{
		if (base > ~(ULONGLONG)0 - (ULONGLONG)move)
			return E_FAIL;
		newoffset = base + (ULONGLONG)move;
	}

	if (newoffset > instance->m_lSize.QuadPart)
		return E_FAIL;

	instance->m_lOffset.QuadPart = newoffset;
	if (instance->m_readAheadData &&
		newoffset >= instance->m_readAheadStart.QuadPart &&
		newoffset - instance->m_readAheadStart.QuadPart <= instance->m_readAheadSize)
	{
		instance->m_readAheadOffset =
			(ULONG)(newoffset - instance->m_readAheadStart.QuadPart);
	}
	else
	{
		CliprdrStream_ClearReadAhead(instance);
	}

	if (plibNewPosition)
		plibNewPosition->QuadPart = instance->m_lOffset.QuadPart;

	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_SetSize(IStream *This, ULARGE_INTEGER libNewSize)
{
	(void)This;
	(void)libNewSize;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_CopyTo(IStream *This, IStream *pstm,
													  ULARGE_INTEGER cb, ULARGE_INTEGER *pcbRead,
													  ULARGE_INTEGER *pcbWritten)
{
	(void)This;
	(void)pstm;
	(void)cb;
	(void)pcbRead;
	(void)pcbWritten;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Commit(IStream *This, DWORD grfCommitFlags)
{
	(void)This;
	(void)grfCommitFlags;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Revert(IStream *This)
{
	(void)This;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_LockRegion(IStream *This, ULARGE_INTEGER libOffset,
														  ULARGE_INTEGER cb, DWORD dwLockType)
{
	(void)This;
	(void)libOffset;
	(void)cb;
	(void)dwLockType;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_UnlockRegion(IStream *This, ULARGE_INTEGER libOffset,
															ULARGE_INTEGER cb, DWORD dwLockType)
{
	(void)This;
	(void)libOffset;
	(void)cb;
	(void)dwLockType;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Stat(IStream *This, STATSTG *pstatstg,
													DWORD grfStatFlag)
{
	CliprdrStream *instance = (CliprdrStream *)This;

	if (!instance)
		return E_INVALIDARG;

	if (pstatstg == NULL)
		return STG_E_INVALIDPOINTER;

	ZeroMemory(pstatstg, sizeof(STATSTG));

	switch (grfStatFlag)
	{
	case STATFLAG_DEFAULT:
		return STG_E_INSUFFICIENTMEMORY;

	case STATFLAG_NONAME:
		pstatstg->cbSize.QuadPart = instance->m_lSize.QuadPart;
		pstatstg->grfLocksSupported = LOCK_EXCLUSIVE;
		pstatstg->grfMode = GENERIC_READ;
		pstatstg->grfStateBits = 0;
		pstatstg->type = STGTY_STREAM;
		break;

	case STATFLAG_NOOPEN:
		return STG_E_INVALIDFLAG;

	default:
		return STG_E_INVALIDFLAG;
	}

	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrStream_Clone(IStream *This, IStream **ppstm)
{
	(void)This;
	(void)ppstm;
	return E_NOTIMPL;
}

static CliprdrStream *CliprdrStream_New(UINT32 connID, UINT64 generation, ULONG index, void *pData, const FILEDESCRIPTORW *dsc)
{
	IStream *iStream = NULL;
	BOOL success = FALSE;
	BOOL isDir = FALSE;
	CliprdrStream *instance = NULL;
	wfClipboard *clipboard = (wfClipboard *)pData;
	BYTE *responseData = NULL;
	ULONG responseSize = 0;

	if (!(pData && dsc))
	{
		return NULL;
	}

	instance = (CliprdrStream *)calloc(1, sizeof(CliprdrStream));

	if (instance)
	{
		instance->m_Dsc = *dsc;
		iStream = &instance->iStream;
		iStream->lpVtbl = (IStreamVtbl *)calloc(1, sizeof(IStreamVtbl));

		if (iStream->lpVtbl)
		{
			iStream->lpVtbl->QueryInterface = CliprdrStream_QueryInterface;
			iStream->lpVtbl->AddRef = CliprdrStream_AddRef;
			iStream->lpVtbl->Release = CliprdrStream_Release;
			iStream->lpVtbl->Read = CliprdrStream_Read;
			iStream->lpVtbl->Write = CliprdrStream_Write;
			iStream->lpVtbl->Seek = CliprdrStream_Seek;
			iStream->lpVtbl->SetSize = CliprdrStream_SetSize;
			iStream->lpVtbl->CopyTo = CliprdrStream_CopyTo;
			iStream->lpVtbl->Commit = CliprdrStream_Commit;
			iStream->lpVtbl->Revert = CliprdrStream_Revert;
			iStream->lpVtbl->LockRegion = CliprdrStream_LockRegion;
			iStream->lpVtbl->UnlockRegion = CliprdrStream_UnlockRegion;
			iStream->lpVtbl->Stat = CliprdrStream_Stat;
			iStream->lpVtbl->Clone = CliprdrStream_Clone;
			instance->m_lRefCount = 1;
			instance->m_lIndex = index;
			instance->m_pData = pData;
			instance->m_lOffset.QuadPart = 0;
			instance->m_connID = connID;
			instance->m_generation = generation;

			if (instance->m_Dsc.dwFlags & FD_ATTRIBUTES)
			{
				if (instance->m_Dsc.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)
					isDir = TRUE;
			}

			if (((instance->m_Dsc.dwFlags & FD_FILESIZE) == 0) && !isDir)
			{
				/* get content size of this stream */
				if (cliprdr_send_request_filecontents(clipboard, instance->m_connID, (void *)instance,
													  instance->m_lIndex, FILECONTENTS_SIZE, 0, 0,
													  8, &responseData, &responseSize) == CHANNEL_RC_OK &&
					responseData && responseSize == sizeof(UINT64))
				{
					CopyMemory(&instance->m_lSize.QuadPart, responseData, sizeof(UINT64));
					success = TRUE;
				}

				if (responseData)
					free(responseData);
			}
			else {
				instance->m_lSize.QuadPart =
				    ((UINT64)instance->m_Dsc.nFileSizeHigh << 32) | instance->m_Dsc.nFileSizeLow;
				success = TRUE;
			}
		}
	}

	if (!success)
	{
		CliprdrStream_Delete(instance);
		instance = NULL;
	}

	return instance;
}

void CliprdrStream_Delete(CliprdrStream *instance)
{
	if (instance)
	{
		if (instance->m_streamToken)
			mdesk_clipboard_stream_release(instance->m_connID, instance->m_streamToken);
		CliprdrStream_ClearReadAhead(instance);
		free(instance->iStream.lpVtbl);
		instance->iStream.lpVtbl = NULL;
		free(instance);
	}
}

static void wf_cliprdr_release_streams(IStream **streams, ULONG count)
{
	ULONG i;

	if (!streams)
		return;

	for (i = 0; i < count; i++)
	{
		if (streams[i])
			CliprdrStream_Release(streams[i]);
	}

	free(streams);
}

static void wf_cliprdr_reset_streams(CliprdrDataObject *instance)
{
	if (!instance)
		return;

	wf_cliprdr_release_streams(instance->m_pStream, instance->m_nStreams);
	instance->m_pStream = NULL;
	instance->m_nStreams = 0;
}

static HRESULT wf_cliprdr_fail_locked_file_descriptor_data(HANDLE descriptor_handle,
															STGMEDIUM *medium,
															CliprdrDataObject *instance,
															IStream **streams,
															ULONG stream_count,
															HRESULT error)
{
	GlobalUnlock(descriptor_handle);
	GlobalFree(descriptor_handle);
	medium->hGlobal = NULL;
	wf_cliprdr_release_streams(streams, stream_count);
	wf_cliprdr_reset_streams(instance);
	return error;
}

/**
 * IDataObject
 */

static LONG cliprdr_lookup_format(CliprdrDataObject *instance, FORMATETC *pFormatEtc)
{
	ULONG i;

	if (!instance || !pFormatEtc)
		return -1;

	for (i = 0; i < instance->m_nNumFormats; i++)
	{
		if ((pFormatEtc->tymed & instance->m_pFormatEtc[i].tymed) &&
			pFormatEtc->cfFormat == instance->m_pFormatEtc[i].cfFormat &&
			pFormatEtc->dwAspect & instance->m_pFormatEtc[i].dwAspect)
		{
			return (LONG)i;
		}
	}

	return -1;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_QueryInterface(IDataObject *This, REFIID riid,
																  void **ppvObject)
{
	(void)This;

	if (!ppvObject)
		return E_INVALIDARG;

	if (IsEqualIID(riid, &IID_IDataObject) || IsEqualIID(riid, &IID_IUnknown))
	{
		IDataObject_AddRef(This);
		*ppvObject = This;
		return S_OK;
	}
	else
	{
		*ppvObject = 0;
		return E_NOINTERFACE;
	}
}

static ULONG STDMETHODCALLTYPE CliprdrDataObject_AddRef(IDataObject *This)
{
	CliprdrDataObject *instance = (CliprdrDataObject *)This;

	if (!instance)
		return E_INVALIDARG;

	return InterlockedIncrement(&instance->m_lRefCount);
}

static ULONG STDMETHODCALLTYPE CliprdrDataObject_Release(IDataObject *This)
{
	LONG count;
	CliprdrDataObject *instance = (CliprdrDataObject *)This;

	if (!instance)
		return E_INVALIDARG;

	count = InterlockedDecrement(&instance->m_lRefCount);

	if (count == 0)
	{
		CliprdrDataObject_Delete(instance);
		return 0;
	}
	else
		return count;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_GetData(IDataObject *This, FORMATETC *pFormatEtc,
														   STGMEDIUM *pMedium)
{
	ULONG i;
	LONG idx;
	CliprdrDataObject *instance = (CliprdrDataObject *)This;
	wfClipboard *clipboard;

	if (!pFormatEtc || !pMedium || !instance)
		return E_INVALIDARG;

	// Not the same process id
	if (instance->m_processID != GetCurrentProcessId())
	{
		return E_INVALIDARG;
	}

	clipboard = (wfClipboard *)instance->m_pData;

	if (!clipboard)
		return E_INVALIDARG;

	/* A private, immediate format identifies our provider across MDesk
	 * processes. Reading the marker never fetches a remote descriptor. */
	if (pFormatEtc->cfFormat == RegisterClipboardFormatW(MDESK_FILE_ORIGIN))
	{
		DWORD *marker;
		if (pFormatEtc->dwAspect != DVASPECT_CONTENT || pFormatEtc->lindex != -1 ||
			!(pFormatEtc->tymed & TYMED_HGLOBAL))
			return DV_E_FORMATETC;
		ZeroMemory(pMedium, sizeof(*pMedium));
		pMedium->hGlobal = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, sizeof(DWORD));
		if (!pMedium->hGlobal) return E_OUTOFMEMORY;
		marker = GlobalLock(pMedium->hGlobal);
		if (!marker) { GlobalFree(pMedium->hGlobal); ZeroMemory(pMedium, sizeof(*pMedium)); return E_OUTOFMEMORY; }
		*marker = 1;
		GlobalUnlock(pMedium->hGlobal);
		pMedium->tymed = TYMED_HGLOBAL;
		return S_OK;
	}

	// If `Ctrl+C` is not pressed yet, do not handle the file paste, and empty the clipboard.
	if (!clipboard->copied && !instance->m_generation) {
		if (try_open_clipboard(clipboard->hwnd)) {
			EmptyClipboard();
			CloseClipboard();
		}
		return E_UNEXPECTED;
	}

	if ((idx = cliprdr_lookup_format(instance, pFormatEtc)) == -1)
	{
		// empty clipboard here?
		return DV_E_FORMATETC;
	}

	pMedium->tymed = instance->m_pFormatEtc[idx].tymed;
	pMedium->pUnkForRelease = 0;

	if (instance->m_pFormatEtc[idx].cfFormat == RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW))
	{
		ULONGLONG started = GetTickCount64();
		cliprdr_trace(instance->m_connID, "paste.descriptors.begin", "generation=%llu format=%u",
			(unsigned long long)instance->m_generation, instance->m_descriptorFormat);
		// FILEGROUPDESCRIPTOR *dsc;
		FILEGROUPDESCRIPTORW *dsc;
		IStream **streams = NULL;
		UINT stream_count = 0;
		SIZE_T hmem_size;
		HANDLE descriptor_handle;
		// DWORD remote_format_id = get_remote_format_id(clipboard, instance->m_pFormatEtc[idx].cfFormat);
		// FIXME: origin code may be failed here???
		if (instance->m_generation)
		{
			descriptor_handle = mdesk_clipboard_descriptors(instance->m_connID, instance->m_generation,
				instance->m_descriptorFormat, &hmem_size);
		}
		else if (cliprdr_send_data_request(instance->m_connID, clipboard, instance->m_pFormatEtc[idx].cfFormat) != 0)
		{
			cliprdr_trace(instance->m_connID, "paste.descriptors.failed", "generation=0 elapsed_ms=%llu",
				(unsigned long long)(GetTickCount64() - started));
			return E_UNEXPECTED;
		}
		else
		{
			descriptor_handle = clipboard->hmem;
			hmem_size = clipboard->hmem_data_len;
			clipboard->hmem = NULL;
			clipboard->hmem_data_len = 0;
		}
		if (!descriptor_handle)
		{
			cliprdr_trace(instance->m_connID, "paste.descriptors.failed", "generation=%llu elapsed_ms=%llu",
				(unsigned long long)instance->m_generation, (unsigned long long)(GetTickCount64() - started));
			return E_UNEXPECTED;
		}
		cliprdr_trace(instance->m_connID, "paste.descriptors.received", "bytes=%llu elapsed_ms=%llu",
			(unsigned long long)hmem_size, (unsigned long long)(GetTickCount64() - started));

		pMedium->hGlobal = descriptor_handle; /* Ownership passes to the OLE consumer on S_OK. */
		/* GlobalLock returns a pointer to the first byte of the memory block,
		 * in which is a FILEGROUPDESCRIPTOR structure, whose first UINT member
		 * is the number of FILEDESCRIPTOR's */
		// dsc = (FILEGROUPDESCRIPTOR *)GlobalLock(clipboard->hmem);
		dsc = (FILEGROUPDESCRIPTORW *)GlobalLock(descriptor_handle);
		if (!dsc)
		{
			pMedium->hGlobal = NULL;
			GlobalFree(descriptor_handle);
			wf_cliprdr_reset_streams(instance);
			return E_UNEXPECTED;
		}

		if (hmem_size < offsetof(FILEGROUPDESCRIPTORW, fgd))
		{
			return wf_cliprdr_fail_locked_file_descriptor_data(
				descriptor_handle, pMedium, instance, NULL, 0, E_UNEXPECTED);
		}

		stream_count = dsc->cItems;
		if (!wf_cliprdr_file_group_descriptor_size_valid(hmem_size, stream_count))
		{
			return wf_cliprdr_fail_locked_file_descriptor_data(
				descriptor_handle, pMedium, instance, NULL, 0, E_UNEXPECTED);
		}

		streams = (IStream **)calloc(stream_count, sizeof(IStream *));
		if (!streams)
		{
			return wf_cliprdr_fail_locked_file_descriptor_data(
				descriptor_handle, pMedium, instance, NULL, 0, E_OUTOFMEMORY);
		}

		for (i = 0; i < stream_count; i++)
		{
			streams[i] =
				(IStream *)CliprdrStream_New(instance->m_connID, instance->m_generation, i, clipboard, &dsc->fgd[i]);
			if (!streams[i])
			{
				return wf_cliprdr_fail_locked_file_descriptor_data(
					descriptor_handle, pMedium, instance, streams, i, E_OUTOFMEMORY);
			}
		}

		GlobalUnlock(descriptor_handle);
		wf_cliprdr_reset_streams(instance);
		instance->m_pStream = streams;
		instance->m_nStreams = stream_count;
		cliprdr_trace(instance->m_connID, "paste.descriptors.ready", "files=%u elapsed_ms=%llu",
			stream_count, (unsigned long long)(GetTickCount64() - started));
		return S_OK;
	}
	else if (instance->m_pFormatEtc[idx].cfFormat == RegisterClipboardFormat(CFSTR_FILECONTENTS))
	{
		if ((pFormatEtc->lindex >= 0) && ((ULONG)pFormatEtc->lindex < instance->m_nStreams))
		{
			pMedium->pstm = instance->m_pStream[pFormatEtc->lindex];
			IDataObject_AddRef(instance->m_pStream[pFormatEtc->lindex]);
		}
		else
			return E_INVALIDARG;
	}
	else
		return E_UNEXPECTED;

	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_GetDataHere(IDataObject *This,
															   FORMATETC *pformatetc,
															   STGMEDIUM *pmedium)
{
	(void)This;
	(void)pformatetc;
	(void)pmedium;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_QueryGetData(IDataObject *This,
																FORMATETC *pformatetc)
{
	CliprdrDataObject *instance = (CliprdrDataObject *)This;

	if (!pformatetc)
		return E_INVALIDARG;

	if (cliprdr_lookup_format(instance, pformatetc) == -1)
		return DV_E_FORMATETC;

	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_GetCanonicalFormatEtc(IDataObject *This,
																		 FORMATETC *pformatetcIn,
																		 FORMATETC *pformatetcOut)
{
	(void)This;
	(void)pformatetcIn;

	if (!pformatetcOut)
		return E_INVALIDARG;

	pformatetcOut->ptd = NULL;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_SetData(IDataObject *This, FORMATETC *pformatetc,
														   STGMEDIUM *pmedium, BOOL fRelease)
{
	(void)This;
	(void)pformatetc;
	(void)pmedium;
	(void)fRelease;
	return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_EnumFormatEtc(IDataObject *This,
																 DWORD dwDirection,
																 IEnumFORMATETC **ppenumFormatEtc)
{
	CliprdrDataObject *instance = (CliprdrDataObject *)This;

	if (!instance || !ppenumFormatEtc)
		return E_INVALIDARG;

	if (dwDirection == DATADIR_GET)
	{
		*ppenumFormatEtc = (IEnumFORMATETC *)CliprdrEnumFORMATETC_New(instance->m_nNumFormats,
																	  instance->m_pFormatEtc);
		return (*ppenumFormatEtc) ? S_OK : E_OUTOFMEMORY;
	}
	else
	{
		return E_NOTIMPL;
	}
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_DAdvise(IDataObject *This, FORMATETC *pformatetc,
														   DWORD advf, IAdviseSink *pAdvSink,
														   DWORD *pdwConnection)
{
	(void)This;
	(void)pformatetc;
	(void)advf;
	(void)pAdvSink;
	(void)pdwConnection;
	return OLE_E_ADVISENOTSUPPORTED;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_DUnadvise(IDataObject *This, DWORD dwConnection)
{
	(void)This;
	(void)dwConnection;
	return OLE_E_ADVISENOTSUPPORTED;
}

static HRESULT STDMETHODCALLTYPE CliprdrDataObject_EnumDAdvise(IDataObject *This,
															   IEnumSTATDATA **ppenumAdvise)
{
	(void)This;
	(void)ppenumAdvise;
	return OLE_E_ADVISENOTSUPPORTED;
}

static CliprdrDataObject *CliprdrDataObject_New(UINT32 connID, FORMATETC *fmtetc, STGMEDIUM *stgmed, ULONG count,
												void *data)
{
	CliprdrDataObject *instance = NULL;
	IDataObject *iDataObject = NULL;
	instance = (CliprdrDataObject *)calloc(1, sizeof(CliprdrDataObject));

	if (!instance)
		goto error;

	instance->m_pFormatEtc = NULL;
	instance->m_pStgMedium = NULL;

	iDataObject = &instance->iDataObject;
	iDataObject->lpVtbl = NULL;
	iDataObject->lpVtbl = (IDataObjectVtbl *)calloc(1, sizeof(IDataObjectVtbl));

	if (!iDataObject->lpVtbl)
		goto error;

	iDataObject->lpVtbl->QueryInterface = CliprdrDataObject_QueryInterface;
	iDataObject->lpVtbl->AddRef = CliprdrDataObject_AddRef;
	iDataObject->lpVtbl->Release = CliprdrDataObject_Release;
	iDataObject->lpVtbl->GetData = CliprdrDataObject_GetData;
	iDataObject->lpVtbl->GetDataHere = CliprdrDataObject_GetDataHere;
	iDataObject->lpVtbl->QueryGetData = CliprdrDataObject_QueryGetData;
	iDataObject->lpVtbl->GetCanonicalFormatEtc = CliprdrDataObject_GetCanonicalFormatEtc;
	iDataObject->lpVtbl->SetData = CliprdrDataObject_SetData;
	iDataObject->lpVtbl->EnumFormatEtc = CliprdrDataObject_EnumFormatEtc;
	iDataObject->lpVtbl->DAdvise = CliprdrDataObject_DAdvise;
	iDataObject->lpVtbl->DUnadvise = CliprdrDataObject_DUnadvise;
	iDataObject->lpVtbl->EnumDAdvise = CliprdrDataObject_EnumDAdvise;
	instance->m_lRefCount = 1;
	instance->m_nNumFormats = count;
	instance->m_pData = data;
	instance->m_nStreams = 0;
	instance->m_pStream = NULL;
	instance->m_processID = GetCurrentProcessId();
	instance->m_connID = connID;

	if (count > 0)
	{
		ULONG i;
		instance->m_pFormatEtc = (FORMATETC *)calloc(count, sizeof(FORMATETC));

		if (!instance->m_pFormatEtc)
			goto error;

		instance->m_pStgMedium = (STGMEDIUM *)calloc(count, sizeof(STGMEDIUM));

		if (!instance->m_pStgMedium)
			goto error;

		for (i = 0; i < count; i++)
		{
			instance->m_pFormatEtc[i] = fmtetc[i];
			instance->m_pStgMedium[i] = stgmed[i];
		}
	}

	return instance;
error:
	if (iDataObject && iDataObject->lpVtbl)
	{
		free(iDataObject->lpVtbl);
	}
	if (instance)
	{
		if (instance->m_pFormatEtc)
		{
			free(instance->m_pFormatEtc);
		}

		if (instance->m_pStgMedium)
		{
			free(instance->m_pStgMedium);
		}

		CliprdrDataObject_Delete(instance);
	}
	return NULL;
}

void CliprdrDataObject_Delete(CliprdrDataObject *instance)
{
	if (instance)
	{
		free(instance->iDataObject.lpVtbl);
		free(instance->m_pFormatEtc);
		free(instance->m_pStgMedium);

		if (instance->m_pStream)
		{
			ULONG i;

			for (i = 0; i < instance->m_nStreams; i++)
				CliprdrStream_Release(instance->m_pStream[i]);

			free(instance->m_pStream);
		}

		free(instance);
	}
}

static BOOL wf_create_file_obj(FILE_OBJECT_REQUEST *request, wfClipboard *clipboard, IDataObject **ppDataObject)
{
	FORMATETC fmtetc[3];
	STGMEDIUM stgmeds[3];

	if (!ppDataObject)
		return FALSE;

	fmtetc[0].cfFormat = RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW);
	fmtetc[0].dwAspect = DVASPECT_CONTENT;
	fmtetc[0].lindex = 0;
	fmtetc[0].ptd = NULL;
	fmtetc[0].tymed = TYMED_HGLOBAL;
	stgmeds[0].tymed = TYMED_HGLOBAL;
	stgmeds[0].hGlobal = NULL;
	stgmeds[0].pUnkForRelease = NULL;
	fmtetc[1].cfFormat = RegisterClipboardFormat(CFSTR_FILECONTENTS);
	fmtetc[1].dwAspect = DVASPECT_CONTENT;
	fmtetc[1].lindex = 0;
	fmtetc[1].ptd = NULL;
	fmtetc[1].tymed = TYMED_ISTREAM;
	stgmeds[1].tymed = TYMED_ISTREAM;
	stgmeds[1].pstm = NULL;
	stgmeds[1].pUnkForRelease = NULL;
	fmtetc[2] = fmtetc[0];
	fmtetc[2].cfFormat = RegisterClipboardFormatW(MDESK_FILE_ORIGIN);
	fmtetc[2].lindex = -1;
	stgmeds[2] = stgmeds[0];
	*ppDataObject = (IDataObject *)CliprdrDataObject_New(request->connID, fmtetc, stgmeds, 3, clipboard);
	if (*ppDataObject)
	{
		((CliprdrDataObject *)*ppDataObject)->m_generation = request->generation;
		((CliprdrDataObject *)*ppDataObject)->m_descriptorFormat = request->descriptorFormat;
	}
	return (*ppDataObject) ? TRUE : FALSE;
}

static void wf_destroy_file_obj(IDataObject *instance)
{
	if (instance)
		IDataObject_Release(instance);
}

/**
 * IEnumFORMATETC
 */

static void cliprdr_format_deep_copy(FORMATETC *dest, FORMATETC *source)
{
	*dest = *source;

	if (source->ptd)
	{
		dest->ptd = (DVTARGETDEVICE *)wf_cliprdr_co_task_mem_alloc(sizeof(DVTARGETDEVICE));

		if (dest->ptd)
			*(dest->ptd) = *(source->ptd);
	}
}

static HRESULT STDMETHODCALLTYPE CliprdrEnumFORMATETC_QueryInterface(IEnumFORMATETC *This,
																	 REFIID riid, void **ppvObject)
{
	(void)This;
	if (!ppvObject)
		return E_INVALIDARG;

	if (IsEqualIID(riid, &IID_IEnumFORMATETC) || IsEqualIID(riid, &IID_IUnknown))
	{
		IEnumFORMATETC_AddRef(This);
		*ppvObject = This;
		return S_OK;
	}
	else
	{
		*ppvObject = 0;
		return E_NOINTERFACE;
	}
}

static ULONG STDMETHODCALLTYPE CliprdrEnumFORMATETC_AddRef(IEnumFORMATETC *This)
{
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance)
		return 0;

	return InterlockedIncrement(&instance->m_lRefCount);
}

static ULONG STDMETHODCALLTYPE CliprdrEnumFORMATETC_Release(IEnumFORMATETC *This)
{
	LONG count;
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance)
		return 0;

	count = InterlockedDecrement(&instance->m_lRefCount);

	if (count == 0)
	{
		CliprdrEnumFORMATETC_Delete(instance);
		return 0;
	}
	else
	{
		return count;
	}
}

static HRESULT STDMETHODCALLTYPE CliprdrEnumFORMATETC_Next(IEnumFORMATETC *This, ULONG celt,
														   FORMATETC *rgelt, ULONG *pceltFetched)
{
	ULONG copied = 0;
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance || !celt || !rgelt)
		return E_INVALIDARG;

	while ((instance->m_nIndex < instance->m_nNumFormats) && (copied < celt))
	{
		cliprdr_format_deep_copy(&rgelt[copied++], &instance->m_pFormatEtc[instance->m_nIndex++]);
	}

	if (pceltFetched != 0)
		*pceltFetched = copied;

	return (copied == celt) ? S_OK : E_FAIL;
}

static HRESULT STDMETHODCALLTYPE CliprdrEnumFORMATETC_Skip(IEnumFORMATETC *This, ULONG celt)
{
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance)
		return E_INVALIDARG;

	if (instance->m_nIndex + (LONG)celt > instance->m_nNumFormats)
		return E_FAIL;

	instance->m_nIndex += celt;
	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrEnumFORMATETC_Reset(IEnumFORMATETC *This)
{
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance)
		return E_INVALIDARG;

	instance->m_nIndex = 0;
	return S_OK;
}

static HRESULT STDMETHODCALLTYPE CliprdrEnumFORMATETC_Clone(IEnumFORMATETC *This,
															IEnumFORMATETC **ppEnum)
{
	CliprdrEnumFORMATETC *instance = (CliprdrEnumFORMATETC *)This;

	if (!instance || !ppEnum)
		return E_INVALIDARG;

	*ppEnum =
		(IEnumFORMATETC *)CliprdrEnumFORMATETC_New(instance->m_nNumFormats, instance->m_pFormatEtc);

	if (!*ppEnum)
		return E_OUTOFMEMORY;

	((CliprdrEnumFORMATETC *)*ppEnum)->m_nIndex = instance->m_nIndex;
	return S_OK;
}

CliprdrEnumFORMATETC *CliprdrEnumFORMATETC_New(ULONG nFormats, FORMATETC *pFormatEtc)
{
	ULONG i;
	CliprdrEnumFORMATETC *instance;
	IEnumFORMATETC *iEnumFORMATETC;

	if ((nFormats != 0) && !pFormatEtc)
		return NULL;

	instance = (CliprdrEnumFORMATETC *)calloc(1, sizeof(CliprdrEnumFORMATETC));

	if (!instance)
		goto error;

	iEnumFORMATETC = &instance->iEnumFORMATETC;
	iEnumFORMATETC->lpVtbl = (IEnumFORMATETCVtbl *)calloc(1, sizeof(IEnumFORMATETCVtbl));

	if (!iEnumFORMATETC->lpVtbl)
		goto error;

	iEnumFORMATETC->lpVtbl->QueryInterface = CliprdrEnumFORMATETC_QueryInterface;
	iEnumFORMATETC->lpVtbl->AddRef = CliprdrEnumFORMATETC_AddRef;
	iEnumFORMATETC->lpVtbl->Release = CliprdrEnumFORMATETC_Release;
	iEnumFORMATETC->lpVtbl->Next = CliprdrEnumFORMATETC_Next;
	iEnumFORMATETC->lpVtbl->Skip = CliprdrEnumFORMATETC_Skip;
	iEnumFORMATETC->lpVtbl->Reset = CliprdrEnumFORMATETC_Reset;
	iEnumFORMATETC->lpVtbl->Clone = CliprdrEnumFORMATETC_Clone;
	instance->m_lRefCount = 1;
	instance->m_nIndex = 0;
	instance->m_nNumFormats = nFormats;

	if (nFormats > 0)
	{
		instance->m_pFormatEtc = (FORMATETC *)calloc(nFormats, sizeof(FORMATETC));

		if (!instance->m_pFormatEtc)
			goto error;

		for (i = 0; i < nFormats; i++)
			cliprdr_format_deep_copy(&instance->m_pFormatEtc[i], &pFormatEtc[i]);
	}

	return instance;
error:
	CliprdrEnumFORMATETC_Delete(instance);
	return NULL;
}

void CliprdrEnumFORMATETC_Delete(CliprdrEnumFORMATETC *instance)
{
	LONG i;

	if (instance)
	{
		free(instance->iEnumFORMATETC.lpVtbl);

		if (instance->m_pFormatEtc)
		{
			for (i = 0; i < instance->m_nNumFormats; i++)
			{
				if (instance->m_pFormatEtc[i].ptd)
					wf_cliprdr_co_task_mem_free(instance->m_pFormatEtc[i].ptd);
			}

			free(instance->m_pFormatEtc);
		}

		free(instance);
	}
}

/***********************************************************************************/

static UINT32 get_local_format_id_by_name(wfClipboard *clipboard, const TCHAR *format_name)
{
	size_t i;
	formatMapping *map;
	WCHAR *unicode_name;
#if !defined(UNICODE)
	size_t size;
	int towchar_count;
#endif

	if (!clipboard || !format_name)
		return 0;

#if defined(UNICODE)
	unicode_name = _wcsdup(format_name);
	if (!unicode_name)
		return 0;
#else
	size = _tcslen(format_name);
	unicode_name = calloc(size + 1, sizeof(WCHAR));

	if (!unicode_name)
		return 0;

	towchar_count = MultiByteToWideChar(CP_OEMCP, 0, format_name, strlen(format_name), NULL, 0);
	if (towchar_count <= 0 || towchar_count > size)
		return 0;
	towchar_count = MultiByteToWideChar(CP_OEMCP, 0, format_name, strlen(format_name), unicode_name, size);
	if (towchar_count <= 0)
		return 0;
#endif

	for (i = 0; i < clipboard->map_size; i++)
	{
		map = &clipboard->format_mappings[i];

		if (map->name)
		{
			if (wcscmp(map->name, unicode_name) == 0)
			{
				free(unicode_name);
				return map->local_format_id;
			}
		}
	}

	free(unicode_name);
	return 0;
}

static BOOL file_transferring(wfClipboard *clipboard)
{
	return get_local_format_id_by_name(clipboard, CFSTR_FILEDESCRIPTORW) ? TRUE : FALSE;
}

static UINT32 get_remote_format_id(wfClipboard *clipboard, UINT32 local_format)
{
	UINT32 i;
	formatMapping *map;

	if (!clipboard)
		return 0;

	for (i = 0; i < clipboard->map_size; i++)
	{
		map = &clipboard->format_mappings[i];

		if (map->local_format_id == local_format)
			return map->remote_format_id;
	}

	return local_format;
}

static BOOL map_ensure_capacity(wfClipboard *clipboard, size_t capacity)
{
	size_t old_size;
	formatMapping *new_map;
	if (!clipboard || !clipboard->format_mappings)
		return FALSE;
	if (capacity > WF_CLIPRDR_MAX_FORMATS || capacity > ((size_t)-1) / sizeof(formatMapping))
		return FALSE;
	if (capacity <= clipboard->map_capacity)
		return TRUE;

	old_size = clipboard->map_capacity;
	new_map = (formatMapping *)realloc(clipboard->format_mappings, sizeof(formatMapping) * capacity);
	if (!new_map)
		return FALSE;
	memset(new_map + old_size, 0, sizeof(formatMapping) * (capacity - old_size));
	clipboard->format_mappings = new_map;
	clipboard->map_capacity = capacity;
	return TRUE;
}

static BOOL clear_format_map(wfClipboard *clipboard)
{
	size_t i;
	formatMapping *map;

	if (!clipboard)
		return FALSE;

	if (clipboard->format_mappings)
	{
		for (i = 0; i < clipboard->map_capacity; i++)
		{
			map = &clipboard->format_mappings[i];
			map->remote_format_id = 0;
			map->local_format_id = 0;
			free(map->name);
			map->name = NULL;
		}
	}

	clipboard->map_size = 0;
	return TRUE;
}

static UINT wf_cliprdr_server_format_list_fail(wfClipboard *clipboard)
{
	clear_format_map(clipboard);
	clipboard->copied = FALSE;
	return ERROR_INTERNAL_ERROR;
}

static UINT cliprdr_send_tempdir(wfClipboard *clipboard)
{
	CLIPRDR_TEMP_DIRECTORY tempDirectory;

	if (!clipboard)
		return -1;

	// to-do:
	// Directly use the environment variable `TEMP` is not safe.
	// But this function is not used for now.
	if (GetEnvironmentVariableA("TEMP", tempDirectory.szTempDir, sizeof(tempDirectory.szTempDir)) ==
		0)
		return -1;

	return clipboard->context->TempDirectory(clipboard->context, &tempDirectory);
}

static BOOL cliprdr_GetUpdatedClipboardFormats(wfClipboard *clipboard, PUINT lpuiFormats,
											   UINT cFormats, PUINT pcFormatsOut)
{
	UINT index = 0;
	UINT format = 0;
	BOOL clipboardOpen = FALSE;

	if (!clipboard->legacyApi)
		return clipboard->GetUpdatedClipboardFormats(lpuiFormats, cFormats, pcFormatsOut);

	clipboardOpen = try_open_clipboard(clipboard->hwnd);

	if (!clipboardOpen)
	{
		*pcFormatsOut = 0;
		return TRUE; /* Other app holding clipboard */
	}

	while (index < cFormats)
	{
		format = EnumClipboardFormats(format);

		if (!format)
			break;

		lpuiFormats[index] = format;
		index++;
	}

	*pcFormatsOut = index;
	CloseClipboard();
	return TRUE;
}

static UINT cliprdr_send_format_list(wfClipboard *clipboard, UINT32 connID)
{
	UINT rc;
	int count = 0;
	UINT32 index;
	UINT32 numFormats = 0;
	UINT32 formatId = 0;
	char formatName[1024];
	CLIPRDR_FORMAT *formats = NULL;
	CLIPRDR_FORMAT_LIST formatList = {0};

	if (!clipboard)
		return ERROR_INTERNAL_ERROR;
	if (is_mdesk_file_clipboard(clipboard))
	{
		cliprdr_trace(connID, "source.offer.suppressed", "reason=mdesk_provider");
		return CHANNEL_RC_OK;
	}

	/* Check for both CF_HDROP (local files) and CFSTR_FILEDESCRIPTORW (RDP/virtual files) */
	{
		UINT fsid_check = RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW);
		if (!IsClipboardFormatAvailable(CF_HDROP) && !IsClipboardFormatAvailable(fsid_check))
		{
			return ERROR_SUCCESS;
		}
	}

	ZeroMemory(&formatList, sizeof(CLIPRDR_FORMAT_LIST));

	/* Ignore if other app is holding clipboard */
	if (try_open_clipboard(clipboard->hwnd))
	{
		// If current process is running as service with SYSTEM user.
		// Clipboard api works fine for text, but copying files works no good.
		// GetLastError() returns various error codes
		count = CountClipboardFormats();
		if (count == 0)
		{
			CloseClipboard();
			return CHANNEL_RC_NULL_DATA;
		}

		numFormats = (UINT32)count;
		/* We advertise two formats even if the source only exposes HDROP. */
		formats = (CLIPRDR_FORMAT *)calloc(2, sizeof(CLIPRDR_FORMAT));

		if (!formats)
		{
			CloseClipboard();
			return CHANNEL_RC_NO_MEMORY;
		}

		index = 0;
		// IsClipboardFormatAvailable(CF_HDROP) is checked above
		UINT fsid = RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW);
		UINT fcid = RegisterClipboardFormat(CFSTR_FILECONTENTS);
		formats[index++].formatId = fsid;
		formats[index++].formatId = fcid;
		numFormats = index;

		if (!CloseClipboard())
		{
			free(formats);
			return ERROR_INTERNAL_ERROR;
		}

		for (index = 0; index < numFormats; index++)
		{
			if (GetClipboardFormatNameA(formats[index].formatId, formatName, sizeof(formatName)))
			{
				formats[index].formatName = _strdup(formatName);
			}
			else
			{
				formats[index].formatName = NULL;
			}
		}
	}
	else
	{
		cliprdr_trace(connID, "local.formats.busy", "formats=%u", numFormats);
	}

	formatList.connID = connID;
	formatList.numFormats = numFormats;
	formatList.formats = formats;
	formatList.msgType = CB_FORMAT_LIST;

	// send
	cliprdr_trace(connID, "local.formats.send", "formats=%u local_hdrop=%u",
		numFormats, IsClipboardFormatAvailable(CF_HDROP));
	rc = clipboard->context->ClientFormatList(clipboard->context, &formatList);
	cliprdr_trace(connID, "local.formats.sent", "formats=%u rc=%u", numFormats, rc);
	// No need to check `rc`, `copied` is only used to indicate `Ctrl+C` is pressed.
	clipboard->copied = TRUE;

	for (index = 0; index < numFormats; index++)
	{
		if (formats[index].formatName != NULL)
		{
			free(formats[index].formatName);
			formats[index].formatName = NULL;
		}
	}
	free(formats);

	return rc;
}

// Ensure the event is not signaled, and reset it if it is.
UINT try_reset_event(HANDLE event)
{
	if (!event)
	{
		return ERROR_INTERNAL_ERROR;
	}

	DWORD result = WaitForSingleObject(event, 0);
	if (result == WAIT_OBJECT_0)
	{
		if (!ResetEvent(event))
		{
			return GetLastError();
		}
		else
		{
			return ERROR_SUCCESS;
		}
	}
	else if (result == WAIT_TIMEOUT)
	{
		return ERROR_SUCCESS;
	}
	else
	{
		return ERROR_INTERNAL_ERROR;
	}
}

UINT wait_response_event(UINT32 connID, wfClipboard *clipboard, HANDLE event, BOOL* recvedFlag, void **data)
{
	UINT rc = ERROR_SUCCESS;
	ULONGLONG started = GetTickCount64();
	BOOL is_format = event == clipboard->formatDataRespEvent;
	if (is_format)
		cliprdr_trace(connID, "response.wait.begin", "kind=descriptors format=%u timeout_secs=%u",
			clipboard->requestedFormatId, clipboard->context->ResponseWaitTimeoutSecs);
	clipboard->context->IsStopped = FALSE;
	DWORD waitOnceTimeoutMillis = 50;
	int waitCount = 1000 * clipboard->context->ResponseWaitTimeoutSecs / waitOnceTimeoutMillis;
	int i = 0;
	for (; i < waitCount; i++)
	{
		DWORD waitRes = WaitForSingleObject(event, waitOnceTimeoutMillis);
		if (waitRes == WAIT_TIMEOUT && clipboard->context->IsStopped == FALSE)
		{
			if ((*recvedFlag) == TRUE) {
				// The data has been received, but the event is still not signaled.
				// We just skip the rest of the waiting and reset the flag.
				*recvedFlag = FALSE;
				// Explicitly set the waitRes to WAIT_OBJECT_0, because we have received the data.
				waitRes = WAIT_OBJECT_0;
			} else {
				// The data has not been received yet, we should continue to wait.
				continue;
			}
		}

		if (!ResetEvent(event))
		{
			// NOTE: critical error here, crash may be better
		}

		if (clipboard->context->IsStopped == TRUE)
		{
			wf_do_empty_cliprdr(clipboard);
			rc = ERROR_INTERNAL_ERROR;
		}

		if (waitRes != WAIT_OBJECT_0)
		{
			cliprdr_trace(connID, "response.wait.failed", "kind=%s wait_rc=%lu stopped=%u elapsed_ms=%llu",
				is_format ? "descriptors" : "contents", waitRes, clipboard->context->IsStopped,
				(unsigned long long)(GetTickCount64() - started));
			return ERROR_INTERNAL_ERROR;
		}

		if ((*data) == NULL)
		{
			rc = ERROR_INTERNAL_ERROR;
		}

		if (is_format || rc != ERROR_SUCCESS || GetTickCount64() - started >= 1000)
			cliprdr_trace(connID, "response.wait.end", "kind=%s rc=%u elapsed_ms=%llu",
				is_format ? "descriptors" : "contents", rc, (unsigned long long)(GetTickCount64() - started));
		return rc;
	}

	if (i == waitCount)
	{
		cliprdr_trace(connID, "response.wait.timeout", "kind=%s format=%u stream=%u stopped=%u elapsed_ms=%llu",
			is_format ? "descriptors" : "contents", clipboard->requestedFormatId,
			is_format ? 0 : clipboard->req_serial, clipboard->context->IsStopped,
			(unsigned long long)(GetTickCount64() - started));
		NOTIFICATION_MESSAGE msg;
		msg.type = 2;
		msg.msg = "clipboard_wait_response_timeout_tip";
		msg.details = NULL;
		clipboard->context->NotifyClipboardMsg(connID, &msg);
		rc = ERROR_INTERNAL_ERROR;

		if (!ResetEvent(event))
		{
			// NOTE: critical error here, crash may be better
		}
	}
	else if ((*data) != NULL)
	{
		if (!ResetEvent(event))
		{
			// NOTE: critical error here, crash may be better
		}
		return ERROR_SUCCESS;
	}

	return ERROR_INTERNAL_ERROR;
}

static UINT cliprdr_send_data_request(UINT32 connID, wfClipboard *clipboard, UINT32 formatId)
{
	UINT rc;
	UINT32 remoteFormatId;
	CLIPRDR_FORMAT_DATA_REQUEST formatDataRequest;

	if (!clipboard || !clipboard->context || !clipboard->context->ClientFormatDataRequest)
		return ERROR_INTERNAL_ERROR;

	rc = try_reset_event(clipboard->formatDataRespEvent);
	if (rc != ERROR_SUCCESS)
	{
		return rc;
	}
	clipboard->formatDataRespReceived = FALSE;

	remoteFormatId = get_remote_format_id(clipboard, formatId);

	formatDataRequest.connID = connID;
	formatDataRequest.requestedFormatId = remoteFormatId;
	clipboard->requestedFormatId = formatId;
	rc = clipboard->context->ClientFormatDataRequest(clipboard->context, &formatDataRequest);
	if (rc != ERROR_SUCCESS)
	{
		return rc;
	}

	return wait_response_event(connID, clipboard, clipboard->formatDataRespEvent, &clipboard->formatDataRespReceived, &clipboard->hmem);
}

UINT cliprdr_send_request_filecontents(wfClipboard *clipboard, UINT32 connID, const void *streamid, ULONG index,
									   UINT32 flag, DWORD positionhigh, DWORD positionlow,
									   ULONG nreq, BYTE **responseData, ULONG *responseSize)
{
	UINT rc;
	CLIPRDR_FILE_CONTENTS_REQUEST fileContentsRequest = {0};

	if (!clipboard || !clipboard->context || !clipboard->context->ClientFileContentsRequest ||
		!responseData || !responseSize || !clipboard->req_fmutex)
		return ERROR_INTERNAL_ERROR;

	*responseData = NULL;
	*responseSize = 0;
	if (WaitForSingleObject(clipboard->req_fmutex, INFINITE) != WAIT_OBJECT_0)
		return ERROR_INTERNAL_ERROR;

	AcquireSRWLockExclusive(&clipboard->req_response_lock);
	clipboard->req_waiting = FALSE;
	if (clipboard->req_fdata)
	{
		free(clipboard->req_fdata);
		clipboard->req_fdata = NULL;
	}
	clipboard->req_fsize = 0;
	ReleaseSRWLockExclusive(&clipboard->req_response_lock);

	rc = try_reset_event(clipboard->req_fevent);
	if (rc != ERROR_SUCCESS)
		goto exit;
	clipboard->req_f_received = FALSE;

	fileContentsRequest.connID = connID;
	AcquireSRWLockExclusive(&clipboard->req_response_lock);
	clipboard->req_serial++;
	if (!clipboard->req_serial) clipboard->req_serial++;
	clipboard->req_conn = connID;
	clipboard->req_limit = nreq;
	clipboard->req_waiting = TRUE;
	fileContentsRequest.streamId = clipboard->req_serial;
	ReleaseSRWLockExclusive(&clipboard->req_response_lock);
	fileContentsRequest.listIndex = index;
	fileContentsRequest.dwFlags = flag;
	fileContentsRequest.nPositionLow = positionlow;
	fileContentsRequest.nPositionHigh = positionhigh;
	fileContentsRequest.cbRequested = nreq;
	fileContentsRequest.clipDataId = 0;
	fileContentsRequest.msgFlags = 0;
	rc = clipboard->context->ClientFileContentsRequest(clipboard->context, &fileContentsRequest);
	if (rc != ERROR_SUCCESS)
		goto exit;

	rc = wait_response_event(connID, clipboard, clipboard->req_fevent,
							 &clipboard->req_f_received, (void **)&clipboard->req_fdata);

exit:
	AcquireSRWLockExclusive(&clipboard->req_response_lock);
	clipboard->req_waiting = FALSE;
	if (rc == CHANNEL_RC_OK)
	{
		*responseData = (BYTE *)clipboard->req_fdata;
		*responseSize = clipboard->req_fsize;
	}
	else if (clipboard->req_fdata)
		free(clipboard->req_fdata);
	clipboard->req_fdata = NULL;
	clipboard->req_fsize = 0;
	ReleaseSRWLockExclusive(&clipboard->req_response_lock);
	if (!ReleaseMutex(clipboard->req_fmutex) && rc == CHANNEL_RC_OK)
		rc = ERROR_INTERNAL_ERROR;
	return rc;
}

static UINT cliprdr_send_response_filecontents(
	wfClipboard *clipboard,
	UINT32 connID,
	UINT16 msgFlags,
	UINT32 streamId,
	UINT32 size,
	BYTE *data)
{
	CLIPRDR_FILE_CONTENTS_RESPONSE fileContentsResponse;

	if (!clipboard || !clipboard->context || !clipboard->context->ClientFileContentsResponse)
	{
		data = NULL;
		size = 0;
		msgFlags = CB_RESPONSE_FAIL;
	}

	fileContentsResponse.connID = connID;
	fileContentsResponse.streamId = streamId;
	fileContentsResponse.cbRequested = size;
	fileContentsResponse.requestedData = data;
	fileContentsResponse.msgFlags = msgFlags;
	return clipboard->context->ClientFileContentsResponse(clipboard->context,
														  &fileContentsResponse);
}

static LRESULT CALLBACK cliprdr_proc(HWND hWnd, UINT Msg, WPARAM wParam, LPARAM lParam)
{
	static wfClipboard *clipboard = NULL;

	switch (Msg)
	{
	case WM_CREATE:
		DEBUG_CLIPRDR("info: WM_CREATE");
		clipboard = (wfClipboard *)((CREATESTRUCT *)lParam)->lpCreateParams;
		clipboard->hwnd = hWnd;

		if (!clipboard->legacyApi)
			clipboard->AddClipboardFormatListener(hWnd);
		else
			clipboard->hWndNextViewer = SetClipboardViewer(hWnd);

		break;

	case WM_CLOSE:
		DEBUG_CLIPRDR("info: WM_CLOSE");

		if (!clipboard->legacyApi)
			clipboard->RemoveClipboardFormatListener(hWnd);

		break;

	case WM_DESTROY:
		if (clipboard->legacyApi)
			ChangeClipboardChain(hWnd, clipboard->hWndNextViewer);

		break;

	case WM_CLIPBOARDUPDATE:
		DEBUG_CLIPRDR("info: WM_CLIPBOARDUPDATE");
		// if (clipboard->sync)
		{
			BOOL own;
			if (IsClipboardFormatAvailable(CF_HDROP) ||
				IsClipboardFormatAvailable(RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW)))
				cliprdr_trace(0, "clipboard.update.begin", "copied=%u", clipboard->copied);
			own = is_mdesk_file_clipboard(clipboard);
			if (own || IsClipboardFormatAvailable(CF_HDROP) ||
				IsClipboardFormatAvailable(RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW)))
				cliprdr_trace(0, "clipboard.update", "self_owner=%u copied=%u local_hdrop=%u",
					own, clipboard->copied, IsClipboardFormatAvailable(CF_HDROP));
			if (!own)
			{
				if (clipboard->hmem)
				{
					GlobalFree(clipboard->hmem);
					clipboard->hmem = NULL;
				}

				cliprdr_send_format_list(clipboard, 0);
			}
		}

		break;

	case WM_RENDERALLFORMATS:
		DEBUG_CLIPRDR("info: WM_RENDERALLFORMATS");

		/* discard all contexts in clipboard */
		if (!try_open_clipboard(clipboard->hwnd))
		{
			DEBUG_CLIPRDR("OpenClipboard failed with 0x%x", GetLastError());
			break;
		}

		EmptyClipboard();
		CloseClipboard();
		break;

	case WM_RENDERFORMAT:
		DEBUG_CLIPRDR("info: WM_RENDERFORMAT");

		// https://docs.microsoft.com/en-us/windows/win32/dataxchg/wm-renderformat?redirectedfrom=MSDN
		// to-do: ensure usage of 0
		if (cliprdr_send_data_request(0, clipboard, (UINT32)wParam) != 0)
		{
			DEBUG_CLIPRDR("error: cliprdr_send_data_request failed.");
			break;
		}

		if (!SetClipboardData((UINT)wParam, clipboard->hmem))
		{
			DEBUG_CLIPRDR("SetClipboardData failed with 0x%x", GetLastError());

			if (clipboard->hmem)
			{
				GlobalFree(clipboard->hmem);
				clipboard->hmem = NULL;
			}
		}

		/* Note: GlobalFree() is not needed when success */
		break;

	case WM_DRAWCLIPBOARD:
		if (clipboard->legacyApi)
		{
			if ((GetClipboardOwner() != clipboard->hwnd) &&
				(S_FALSE == OleIsCurrentClipboard(clipboard->data_obj)))
			{
				cliprdr_send_format_list(clipboard, 0);
			}

			SendMessage(clipboard->hWndNextViewer, Msg, wParam, lParam);
		}

		break;

	case WM_CHANGECBCHAIN:
		if (clipboard->legacyApi)
		{
			HWND hWndCurrViewer = (HWND)wParam;
			HWND hWndNextViewer = (HWND)lParam;

			if (hWndCurrViewer == clipboard->hWndNextViewer)
				clipboard->hWndNextViewer = hWndNextViewer;
			else if (clipboard->hWndNextViewer)
				SendMessage(clipboard->hWndNextViewer, Msg, wParam, lParam);
		}

		break;

	case WM_CLIPRDR_MESSAGE:
		DEBUG_CLIPRDR("info: WM_CLIPRDR_MESSAGE");

		switch (wParam)
		{
		case SOURCE_REQUEST:
			/* COM may pump messages while invoking another provider. A nested
			 * source request must not overwrite the current source/TLS reply. */
			if (!clipboard->source_busy)
			{
				int more;
				clipboard->source_busy = TRUE;
				more = mdesk_clipboard_run_source_request(clipboard->context);
				clipboard->source_busy = FALSE;
				if (more) PostMessage(hWnd, WM_CLIPRDR_MESSAGE, SOURCE_REQUEST, 0);
			}
			break;
		case OLE_EMPTYCLIPBOARD:
			/* Connection-specific cleanup stays on the owning apartment. */
			if (clipboard->data_obj &&
				((CliprdrDataObject *)clipboard->data_obj)->m_connID == (UINT32)lParam)
				wf_do_empty_cliprdr(clipboard);
			break;
		case OLE_SETCLIPBOARD:
		{
			ULONGLONG started = GetTickCount64();
			FILE_OBJECT_REQUEST *request = (FILE_OBJECT_REQUEST *)lParam;
			DEBUG_CLIPRDR("info: OLE_SETCLIPBOARD");
			cliprdr_trace(request->connID, "remote.apply.begin", "generation=%llu format=%u",
				(unsigned long long)request->generation, request->descriptorFormat);

			if (WaitForSingleObject(clipboard->data_obj_mutex, INFINITE) != WAIT_OBJECT_0)
			{
				cliprdr_trace(request->connID, "remote.apply.mutex_failed", "elapsed_ms=%llu",
					(unsigned long long)(GetTickCount64() - started));
				break;
			}
			cliprdr_trace(request->connID, "remote.apply.mutex_acquired", "elapsed_ms=%llu",
				(unsigned long long)(GetTickCount64() - started));

			if (clipboard->data_obj != NULL)
			{
				wf_destroy_file_obj(clipboard->data_obj);
				clipboard->data_obj = NULL;
			}
			if (wf_create_file_obj((FILE_OBJECT_REQUEST *)lParam, clipboard, &clipboard->data_obj))
			{
				cliprdr_trace(request->connID, "remote.ole_set.begin", "elapsed_ms=%llu",
					(unsigned long long)(GetTickCount64() - started));
				HRESULT res = OleSetClipboard(clipboard->data_obj);
				cliprdr_trace(request->connID, "remote.ole_set.end", "hr=0x%08lx elapsed_ms=%llu",
					(unsigned long)res, (unsigned long long)(GetTickCount64() - started));
				if (res != S_OK)
				{
					wf_destroy_file_obj(clipboard->data_obj);
					clipboard->data_obj = NULL;
				}
			}
			cliprdr_trace(request->connID, "remote.apply.end", "object_ready=%u elapsed_ms=%llu",
				clipboard->data_obj != NULL, (unsigned long long)(GetTickCount64() - started));
			free((void *)lParam);

			if (!ReleaseMutex(clipboard->data_obj_mutex))
			{
				// critical error!!!
			}

			break;
		}

		case DELAYED_RENDERING:
			FORMAT_IDS *format_ids = (FORMAT_IDS *)lParam;
			if (!try_open_clipboard(clipboard->hwnd))
			{
				// failed to open clipboard
				free(format_ids->formats);
				free(format_ids);
				break;
			}

			for (UINT32 i = 0; i < format_ids->size; ++i)
			{
				if (cliprdr_send_data_request(format_ids->connID, clipboard, format_ids->formats[i]) != 0)
				{
					DEBUG_CLIPRDR("error: cliprdr_send_data_request failed.");
					continue;
				}

				if (!SetClipboardData(format_ids->formats[i], clipboard->hmem))
				{
					printf("SetClipboardData failed with 0x%x\n", GetLastError());
					DEBUG_CLIPRDR("SetClipboardData failed with 0x%x", GetLastError());

					if (clipboard->hmem)
					{
						GlobalFree(clipboard->hmem);
						clipboard->hmem = NULL;
					}
				}
			}

			if (!CloseClipboard() && GetLastError())
			{
				// failed to close clipboard?
			}

			free(format_ids->formats);
			free(format_ids);
			break;

		default:
			break;
		}

		break;

	case WM_DESTROYCLIPBOARD:
		// to-do: clear clipboard data?
	case WM_ASKCBFORMATNAME:
	case WM_HSCROLLCLIPBOARD:
	case WM_PAINTCLIPBOARD:
	case WM_SIZECLIPBOARD:
	case WM_VSCROLLCLIPBOARD:
	default:
		return DefWindowProc(hWnd, Msg, wParam, lParam);
	}

	return 0;
}

static int create_cliprdr_window(wfClipboard *clipboard)
{
	WNDCLASSEX wnd_cls;
	ZeroMemory(&wnd_cls, sizeof(WNDCLASSEX));
	wnd_cls.cbSize = sizeof(WNDCLASSEX);
	wnd_cls.style = CS_OWNDC;
	wnd_cls.lpfnWndProc = cliprdr_proc;
	wnd_cls.cbClsExtra = 0;
	wnd_cls.cbWndExtra = 0;
	wnd_cls.hIcon = NULL;
	wnd_cls.hCursor = NULL;
	wnd_cls.hbrBackground = NULL;
	wnd_cls.lpszMenuName = NULL;
	wnd_cls.lpszClassName = _T("ClipboardHiddenMessageProcessor");
	wnd_cls.hInstance = GetModuleHandle(NULL);
	wnd_cls.hIconSm = NULL;
	RegisterClassEx(&wnd_cls);
	clipboard->hwnd =
		CreateWindowEx(WS_EX_LEFT, _T("ClipboardHiddenMessageProcessor"), _T("rdpclip"), 0, 0, 0, 0,
					   0, HWND_MESSAGE, NULL, GetModuleHandle(NULL), clipboard);

	if (!clipboard->hwnd)
	{
		DEBUG_CLIPRDR("error: CreateWindowEx failed with %x.", GetLastError());
		return -1;
	}

	return 0;
}

static DWORD WINAPI cliprdr_thread_func(LPVOID arg)
{
	int ret;
	MSG msg;
	BOOL mcode;
	wfClipboard *clipboard = (wfClipboard *)arg;
	OleInitialize(0);

	if ((ret = create_cliprdr_window(clipboard)) != 0)
	{
		OleUninitialize();
		DEBUG_CLIPRDR("error: create clipboard window failed.");
		return 0;
	}

	while ((mcode = GetMessage(&msg, 0, 0, 0)) != 0)
	{
		if (mcode == -1)
		{
			DEBUG_CLIPRDR("error: clipboard thread GetMessage failed.");
			break;
		}
		else
		{
			TranslateMessage(&msg);
			DispatchMessage(&msg);
		}
	}

	clear_source_stream(clipboard);
	OleUninitialize();
	return 0;
}

BOOL wf_cliprdr_post_source(CliprdrClientContext *context)
{
	wfClipboard *cb = context ? (wfClipboard *)context->Custom : NULL;
	return cb && cb->hwnd && PostMessage(cb->hwnd, WM_CLIPRDR_MESSAGE, SOURCE_REQUEST, 0);
}

static void clear_source_stream(wfClipboard *clipboard)
{
	if (clipboard->source_medium.tymed) ReleaseStgMedium(&clipboard->source_medium);
	ZeroMemory(&clipboard->source_medium, sizeof(clipboard->source_medium));
	clipboard->source_stream = NULL;
	clipboard->source_stream_id = clipboard->source_stream_conn = clipboard->source_stream_index = 0;
	clipboard->source_stream_offset = 0;
}

static void clear_file_array(wfClipboard *clipboard)
{
	size_t i;

	if (!clipboard)
		return;

	/* clear file_names array */
	if (clipboard->file_names)
	{
		for (i = 0; i < clipboard->nFiles; i++)
		{
			free(clipboard->file_names[i]);
			clipboard->file_names[i] = NULL;
		}

		free(clipboard->file_names);
		clipboard->file_names = NULL;
	}

	/* clear fileDescriptor array */
	if (clipboard->fileDescriptor)
	{
		for (i = 0; i < clipboard->nFiles; i++)
		{
			free(clipboard->fileDescriptor[i]);
			clipboard->fileDescriptor[i] = NULL;
		}

		free(clipboard->fileDescriptor);
		clipboard->fileDescriptor = NULL;
	}

	clipboard->file_array_size = 0;
	clipboard->nFiles = 0;
	clipboard->first_file_index = (size_t)-1;
}

static BOOL wf_cliprdr_get_file_contents(WCHAR *file_name, BYTE *buffer, LONG positionLow,
										 LONG positionHigh, DWORD nRequested, DWORD *puSize)
{
	BOOL res = FALSE;
	HANDLE hFile = NULL;
	DWORD nGet, rc;

	if (!file_name || !buffer || !puSize)
	{
		printf("get file contents Invalid Arguments.\n");
		return FALSE;
	}

	hFile = mdesk_clipboard_open_file_for_read(file_name);

	if (hFile == INVALID_HANDLE_VALUE)
		return FALSE;

	rc = SetFilePointer(hFile, positionLow, &positionHigh, FILE_BEGIN);

	if (rc == INVALID_SET_FILE_POINTER)
		goto error;

	if (!ReadFile(hFile, buffer, nRequested, &nGet, NULL))
	{
		DEBUG_CLIPRDR("ReadFile failed with 0x%08lX.", GetLastError());
		goto error;
	}

	res = TRUE;
error:
	if (hFile)
	{
		if (!CloseHandle(hFile))
			res = FALSE;
	}

	if (res)
		*puSize = nGet;

	return res;
}

/* path_name has a '\' at the end. e.g. c:\newfolder\, file_name is c:\newfolder\new.txt */
static FILEDESCRIPTORW *wf_cliprdr_get_file_descriptor(WCHAR *file_name, size_t pathLen)
{
	HANDLE hFile = NULL;
	FILEDESCRIPTORW *fd = NULL;
	fd = (FILEDESCRIPTORW *)calloc(1, sizeof(FILEDESCRIPTORW));

	if (!fd)
		return NULL;

	hFile = mdesk_clipboard_open_file_for_read(file_name);

	if (hFile == INVALID_HANDLE_VALUE)
	{
		free(fd);
		return NULL;
	}

	// to-do: use `fd->dwFlags = FD_ATTRIBUTES | FD_FILESIZE | FD_WRITESTIME | FD_PROGRESSUI`.
	// We keep `fd->dwFlags = FD_ATTRIBUTES | FD_WRITESTIME | FD_PROGRESSUI` for compatibility.
	// fd->dwFlags = FD_ATTRIBUTES | FD_FILESIZE | FD_WRITESTIME | FD_PROGRESSUI;
	fd->dwFlags = FD_ATTRIBUTES | FD_WRITESTIME | FD_PROGRESSUI;
	fd->dwFileAttributes = GetFileAttributesW(file_name);
	if (fd->dwFileAttributes == INVALID_FILE_ATTRIBUTES)
	{
		// TODO: debug handle some errors
	}

	if (!GetFileTime(hFile, NULL, NULL, &fd->ftLastWriteTime))
	{
		fd->dwFlags &= ~FD_WRITESTIME;
	}

	fd->nFileSizeLow = GetFileSize(hFile, &fd->nFileSizeHigh);
	if ((wcslen(file_name + pathLen) + 1) > sizeof(fd->cFileName) / sizeof(fd->cFileName[0]))
	{
		// The file name is too long, which is not a normal case.
		// So we just return NULL.
		CloseHandle(hFile);
		free(fd);
		return NULL;
	}

	wcsncpy_s(fd->cFileName, sizeof(fd->cFileName) / sizeof(fd->cFileName[0]), file_name + pathLen, wcslen(file_name + pathLen) + 1);
	CloseHandle(hFile);

	return fd;
}

static BOOL wf_cliprdr_array_ensure_capacity(wfClipboard *clipboard)
{
	if (!clipboard)
		return FALSE;

	if (clipboard->nFiles == clipboard->file_array_size)
	{
		size_t new_size;
		FILEDESCRIPTORW **new_fd;
		WCHAR **new_name;
		new_size = (clipboard->file_array_size + 1) * 2;
		new_fd = (FILEDESCRIPTORW **)realloc(clipboard->fileDescriptor,
											 new_size * sizeof(FILEDESCRIPTORW *));

		if (new_fd)
			clipboard->fileDescriptor = new_fd;

		new_name = (WCHAR **)realloc(clipboard->file_names, new_size * sizeof(WCHAR *));

		if (new_name)
			clipboard->file_names = new_name;

		if (!new_fd || !new_name)
			return FALSE;

		clipboard->file_array_size = new_size;
	}

	return TRUE;
}

static BOOL wf_cliprdr_add_to_file_arrays(wfClipboard *clipboard, WCHAR *full_file_name,
										  size_t pathLen)
{
	if (!wf_cliprdr_array_ensure_capacity(clipboard))
		return FALSE;

	// `MAX_PATH` is long enough for the file name.
	// So we just return FALSE if the file name is too long, which is not a normal case.
	if ((wcslen(full_file_name) + 1) > MAX_PATH)
		return FALSE;

	/* add to name array */
	clipboard->file_names[clipboard->nFiles] = (LPWSTR)calloc(MAX_PATH, sizeof(WCHAR));

	if (!clipboard->file_names[clipboard->nFiles])
		return FALSE;

	wcsncpy_s(clipboard->file_names[clipboard->nFiles], MAX_PATH, full_file_name, wcslen(full_file_name) + 1);
	/* add to descriptor array */
	clipboard->fileDescriptor[clipboard->nFiles] =
		wf_cliprdr_get_file_descriptor(full_file_name, pathLen);

	if (!clipboard->fileDescriptor[clipboard->nFiles])
	{
		free(clipboard->file_names[clipboard->nFiles]);
		return FALSE;
	}

	if ((clipboard->fileDescriptor[clipboard->nFiles]->dwFileAttributes &
		 FILE_ATTRIBUTE_DIRECTORY) == 0) {
		clipboard->first_file_index = clipboard->nFiles;
	}

	clipboard->nFiles++;
	if (clipboard->nFiles % 1024 == 0)
		cliprdr_trace(0, "descriptors.enumerate.progress", "files=%llu", (unsigned long long)clipboard->nFiles);
	return TRUE;
}

static BOOL wf_cliprdr_traverse_directory(wfClipboard *clipboard, WCHAR *Dir, size_t pathLen)
{
	HANDLE hFind;
	WCHAR DirSpec[MAX_PATH];
	WIN32_FIND_DATAW FindFileData;

	if (!clipboard || !Dir)
		return FALSE;

	if (wcslen(Dir) + 3 > MAX_PATH)
		return FALSE;
	StringCchCopyW(DirSpec, MAX_PATH, Dir);
	StringCchCatW(DirSpec, MAX_PATH, L"\\*");

	// hFind = FindFirstFile(DirSpec, &FindFileData);
	hFind = mdesk_clipboard_find_first_file(DirSpec, &FindFileData);

	if (hFind == INVALID_HANDLE_VALUE)
	{
		// printf("FindFirstFile failed with 0x%x.\n", GetLastError());
		DEBUG_CLIPRDR("FindFirstFile failed with 0x%x.", GetLastError());
		return FALSE;
	}

	while (FindNextFileW(hFind, &FindFileData))
	{
		// if ((FindFileData.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 &&
		//         wcscmp(FindFileData.cFileName, _T(".")) == 0 ||
		//     wcscmp(FindFileData.cFileName, _T("..")) == 0)
		if ((FindFileData.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 &&
				wcscmp(FindFileData.cFileName, L".") == 0 ||
			wcscmp(FindFileData.cFileName, L"..") == 0)
		{
			continue;
		}

		if ((FindFileData.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0)
		{
			WCHAR DirAdd[MAX_PATH];
			if (wcslen(Dir) + wcslen(FindFileData.cFileName) + 2 > MAX_PATH)
				return FALSE;
			StringCchCopyW(DirAdd, MAX_PATH, Dir);
			StringCchCatW(DirAdd, MAX_PATH, L"\\");
			StringCchCatW(DirAdd, MAX_PATH, FindFileData.cFileName);

			if (!wf_cliprdr_add_to_file_arrays(clipboard, DirAdd, pathLen))
				return FALSE;

			if (!wf_cliprdr_traverse_directory(clipboard, DirAdd, pathLen))
				return FALSE;
		}
		else
		{
			WCHAR fileName[MAX_PATH];
			if (wcslen(Dir) + wcslen(FindFileData.cFileName) + 2 > MAX_PATH)
				return FALSE;
			StringCchCopyW(fileName, MAX_PATH, Dir);
			StringCchCatW(fileName, MAX_PATH, L"\\");
			StringCchCatW(fileName, MAX_PATH, FindFileData.cFileName);

			if (!wf_cliprdr_add_to_file_arrays(clipboard, fileName, pathLen))
				return FALSE;
		}
	}

	FindClose(hFind);
	return TRUE;
}

static UINT wf_cliprdr_send_client_capabilities(wfClipboard *clipboard)
{
	CLIPRDR_CAPABILITIES capabilities;
	CLIPRDR_GENERAL_CAPABILITY_SET generalCapabilitySet;

	if (!clipboard || !clipboard->context)
		return ERROR_INTERNAL_ERROR;

	// Ignore ClientCapabilities for now
	if (!clipboard->context->ClientCapabilities)
	{
		return CHANNEL_RC_OK;
	}

	capabilities.connID = 0;
	capabilities.cCapabilitiesSets = 1;
	capabilities.capabilitySets = (CLIPRDR_CAPABILITY_SET *)&(generalCapabilitySet);
	generalCapabilitySet.capabilitySetType = CB_CAPSTYPE_GENERAL;
	generalCapabilitySet.capabilitySetLength = 12;
	generalCapabilitySet.version = CB_CAPS_VERSION_2;
	generalCapabilitySet.generalFlags =
		CB_USE_LONG_FORMAT_NAMES | CB_STREAM_FILECLIP_ENABLED | CB_FILECLIP_NO_FILE_PATHS;
	return clipboard->context->ClientCapabilities(clipboard->context, &capabilities);
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT wf_cliprdr_monitor_ready(CliprdrClientContext *context,
									 const CLIPRDR_MONITOR_READY *monitorReady)
{
	UINT rc;
	wfClipboard *clipboard = (wfClipboard *)context->Custom;

	if (!context || !monitorReady)
		return ERROR_INTERNAL_ERROR;

	clipboard->sync = TRUE;
	rc = wf_cliprdr_send_client_capabilities(clipboard);

	if (rc != CHANNEL_RC_OK)
		return rc;

	return rc;
	// Don't send format list here, because we don't want to paste files copied before the connection.
	// return cliprdr_send_format_list(clipboard, monitorReady->connID);
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT wf_cliprdr_server_capabilities(CliprdrClientContext *context,
										   const CLIPRDR_CAPABILITIES *capabilities)
{
	UINT32 index;
	CLIPRDR_CAPABILITY_SET *capabilitySet;
	wfClipboard *clipboard = (wfClipboard *)context->Custom;

	if (!context || !capabilities)
		return ERROR_INTERNAL_ERROR;

	for (index = 0; index < capabilities->cCapabilitiesSets; index++)
	{
		capabilitySet = &(capabilities->capabilitySets[index]);

		if ((capabilitySet->capabilitySetType == CB_CAPSTYPE_GENERAL) &&
			(capabilitySet->capabilitySetLength >= CB_CAPSTYPE_GENERAL_LEN))
		{
			CLIPRDR_GENERAL_CAPABILITY_SET *generalCapabilitySet =
				(CLIPRDR_GENERAL_CAPABILITY_SET *)capabilitySet;
			clipboard->capabilities = generalCapabilitySet->generalFlags;
			break;
		}
	}

	return CHANNEL_RC_OK;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT wf_cliprdr_server_format_list(CliprdrClientContext *context,
										  const CLIPRDR_FORMAT_LIST *formatList)
{
	UINT rc = ERROR_INTERNAL_ERROR;
	UINT32 i;
	formatMapping *mapping;
	CLIPRDR_FORMAT *format;
	wfClipboard *clipboard = NULL;

	if (!context || !formatList)
		return ERROR_INTERNAL_ERROR;
	
	clipboard = (wfClipboard *)context->Custom;
	if (!clipboard)
		return ERROR_INTERNAL_ERROR;
	cliprdr_trace(formatList->connID, "remote.formats.received", "formats=%u enable_files=%u",
		formatList->numFormats, context->EnableFiles);

	if (!clear_format_map(clipboard))
		return ERROR_INTERNAL_ERROR;
	clipboard->copied = FALSE;
	if (formatList->numFormats > WF_CLIPRDR_MAX_FORMATS ||
		(formatList->numFormats > 0 && !formatList->formats))
		return ERROR_INTERNAL_ERROR;
	if (!map_ensure_capacity(clipboard, formatList->numFormats))
		return ERROR_INTERNAL_ERROR;

	clipboard->copied = TRUE;

	for (i = 0; i < formatList->numFormats; i++)
	{
		format = &(formatList->formats[i]);
		mapping = &(clipboard->format_mappings[i]);
		mapping->remote_format_id = format->formatId;

		if (format->formatName)
		{
			size_t name_len;
			int size;
			if (!wf_cliprdr_bounded_strlen(format->formatName,
				WF_CLIPRDR_MAX_FORMAT_NAME_UTF8_BYTES, &name_len) || name_len == 0)
				return wf_cliprdr_server_format_list_fail(clipboard);
			size = MultiByteToWideChar(CP_UTF8, 0, format->formatName, (int)name_len, NULL, 0);
			if (size <= 0 || (UINT)size > WF_CLIPRDR_MAX_FORMAT_NAME_WCHARS)
				return wf_cliprdr_server_format_list_fail(clipboard);
			mapping->name = calloc((size_t)size + 1, sizeof(WCHAR));
			if (!mapping->name)
				return wf_cliprdr_server_format_list_fail(clipboard);
			if (MultiByteToWideChar(CP_UTF8, 0, format->formatName, (int)name_len,
				mapping->name, size) != size)
				return wf_cliprdr_server_format_list_fail(clipboard);
			/* The remote ID is opaque; only the locally registered format must be valid. */
			mapping->local_format_id = RegisterClipboardFormatW((LPWSTR)mapping->name);
			if (mapping->local_format_id == 0)
				return wf_cliprdr_server_format_list_fail(clipboard);
		}
		else
		{
			mapping->name = NULL;
			mapping->local_format_id = mapping->remote_format_id;
		}

		clipboard->map_size++;
	}

	if (file_transferring(clipboard))
	{
		if (context->EnableFiles)
		{
			FILE_OBJECT_REQUEST *p_conn_id = (FILE_OBJECT_REQUEST *)calloc(1, sizeof(FILE_OBJECT_REQUEST));
			if (p_conn_id) {
				p_conn_id->connID = formatList->connID;
				p_conn_id->generation = mdesk_clipboard_remote_generation(formatList->connID);
				p_conn_id->descriptorFormat = get_remote_format_id(clipboard, RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW));
				cliprdr_trace(formatList->connID, "remote.apply.post", "generation=%llu format=%u",
					(unsigned long long)p_conn_id->generation, p_conn_id->descriptorFormat);
				if (PostMessage(clipboard->hwnd, WM_CLIPRDR_MESSAGE, OLE_SETCLIPBOARD, p_conn_id))
					rc = CHANNEL_RC_OK;
				else
					free(p_conn_id);
			}
		}
		else
		{
			rc = CHANNEL_RC_OK;
		}
	}
	else
	{
		if (context->EnableOthers)
		{
			if (!try_open_clipboard(clipboard->hwnd))
				return CHANNEL_RC_OK; /* Ignore, other app holding clipboard */

			if (EmptyClipboard())
			{
				// Modified: do not apply delayed rendering
				// for (i = 0; i < (UINT32)clipboard->map_size; i++)
				//    SetClipboardData(clipboard->format_mappings[i].local_format_id, NULL);

				FORMAT_IDS *format_ids = (FORMAT_IDS *)calloc(1, sizeof(FORMAT_IDS));
				if (format_ids)
				{
					format_ids->connID = formatList->connID;
					format_ids->size = (UINT32)clipboard->map_size;
					format_ids->formats = (UINT32 *)calloc(format_ids->size, sizeof(UINT32));
					if (format_ids->formats)
					{
						for (i = 0; i < format_ids->size; ++i)
						{
							format_ids->formats[i] = clipboard->format_mappings[i].local_format_id;
						}
						if (PostMessage(clipboard->hwnd, WM_CLIPRDR_MESSAGE, DELAYED_RENDERING, format_ids))
						{
							rc = CHANNEL_RC_OK;
						}
						else
						{
							rc = ERROR_INTERNAL_ERROR;
						}
					}
					else
					{
						rc = ERROR_INTERNAL_ERROR;
					}
				}
				else
				{
					rc = ERROR_INTERNAL_ERROR;
				}
			}

			if (!CloseClipboard() && GetLastError())
				return ERROR_INTERNAL_ERROR;
		}
		else
		{
			rc = CHANNEL_RC_OK;
		}
	}

	return rc;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_format_list_response(CliprdrClientContext *context,
									   const CLIPRDR_FORMAT_LIST_RESPONSE *formatListResponse)
{
	(void)context;
	(void)formatListResponse;

	if (formatListResponse->msgFlags != CB_RESPONSE_OK)
		return E_FAIL;

	return CHANNEL_RC_OK;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_lock_clipboard_data(CliprdrClientContext *context,
									  const CLIPRDR_LOCK_CLIPBOARD_DATA *lockClipboardData)
{
	(void)context;
	(void)lockClipboardData;
	return CHANNEL_RC_OK;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_unlock_clipboard_data(CliprdrClientContext *context,
										const CLIPRDR_UNLOCK_CLIPBOARD_DATA *unlockClipboardData)
{
	(void)context;
	(void)unlockClipboardData;
	return CHANNEL_RC_OK;
}

static BOOL wf_cliprdr_process_filename(wfClipboard *clipboard, WCHAR *wFileName, size_t str_len)
{
	size_t pathLen;
	size_t offset = str_len;

	if (!clipboard || !wFileName)
		return FALSE;

	/* find the last '\' in full file name */
	while (offset > 0)
	{
		if (wFileName[offset] == L'\\')
			break;
		else
			offset--;
	}

	pathLen = offset + 1;

	if (!wf_cliprdr_add_to_file_arrays(clipboard, wFileName, pathLen))
		return FALSE;

	if ((clipboard->fileDescriptor[clipboard->nFiles - 1]->dwFileAttributes &
		 FILE_ATTRIBUTE_DIRECTORY) != 0)
	{
		/* this is a directory */
		if (!wf_cliprdr_traverse_directory(clipboard, wFileName, pathLen))
			return FALSE;
	}

	return TRUE;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_format_data_request(CliprdrClientContext *context,
									  const CLIPRDR_FORMAT_DATA_REQUEST *formatDataRequest)
{
	UINT rc = ERROR_SUCCESS;
	size_t size = 0;
	void *buff = NULL;
	char *globlemem = NULL;
	HANDLE hClipdata = NULL;
	UINT32 requestedFormatId;
	CLIPRDR_FORMAT_DATA_RESPONSE response;
	wfClipboard *clipboard;
	DWORD sourceSequence = GetClipboardSequenceNumber();
	ULONGLONG started = GetTickCount64();

	if (!context || !formatDataRequest)
	{
		return ERROR_INTERNAL_ERROR;
	}

	clipboard = (wfClipboard *)context->Custom;

	if (!clipboard)
	{
		return ERROR_INTERNAL_ERROR;
	}

	requestedFormatId = formatDataRequest->requestedFormatId;

	if (requestedFormatId == RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW))
	{
		size_t len;
		size_t i;
		WCHAR *wFileName;
		HRESULT result;
		LPDATAOBJECT dataObj;
		FORMATETC format_etc;
		STGMEDIUM stg_medium;
		DROPFILES *dropFiles;
		FILEGROUPDESCRIPTORW *groupDsc;
		/* Never call GetData on our remote provider: it would request the
		 * same metadata back from the peer and wait for itself. */
		if (is_mdesk_file_clipboard(clipboard))
		{
			cliprdr_trace(formatDataRequest->connID, "source.request.rejected", "reason=mdesk_provider");
			rc = ERROR_INTERNAL_ERROR;
			goto exit;
		}
		clear_source_stream(clipboard);
		clipboard->source_sequence = 0;
		cliprdr_trace(formatDataRequest->connID, "source.ole_get.begin", "format=%u", requestedFormatId);
		result = OleGetClipboard(&dataObj);
		cliprdr_trace(formatDataRequest->connID, "source.ole_get.end", "hr=0x%08lx elapsed_ms=%llu",
			(unsigned long)result, (unsigned long long)(GetTickCount64() - started));

		if (FAILED(result))
		{
			rc = ERROR_INTERNAL_ERROR;
			goto exit;
		}

		ZeroMemory(&format_etc, sizeof(FORMATETC));
		ZeroMemory(&stg_medium, sizeof(STGMEDIUM));
		/* get DROPFILES struct from OLE */
		format_etc.cfFormat = CF_HDROP;
		format_etc.tymed = TYMED_HGLOBAL;
		format_etc.dwAspect = 1;
		format_etc.lindex = -1;
		cliprdr_trace(formatDataRequest->connID, "source.hdrop.begin", "format=%u", requestedFormatId);
		result = IDataObject_GetData(dataObj, &format_etc, &stg_medium);
		cliprdr_trace(formatDataRequest->connID, "source.hdrop.end", "hr=0x%08lx elapsed_ms=%llu",
			(unsigned long)result, (unsigned long long)(GetTickCount64() - started));

		if (FAILED(result))
		{
			/* CF_HDROP not available - try CFSTR_FILEDESCRIPTORW directly (RDP/virtual files) */
			FORMATETC fgd_etc;
			STGMEDIUM fgd_stg;
			FILEGROUPDESCRIPTORW *fgd;
			ZeroMemory(&fgd_etc, sizeof(FORMATETC));
			ZeroMemory(&fgd_stg, sizeof(STGMEDIUM));
			fgd_etc.cfFormat = RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW);
			fgd_etc.tymed = TYMED_HGLOBAL;
			fgd_etc.dwAspect = DVASPECT_CONTENT;
			fgd_etc.lindex = -1;
			cliprdr_trace(formatDataRequest->connID, "source.virtual_descriptors.begin", "format=%u", requestedFormatId);
			result = IDataObject_GetData(dataObj, &fgd_etc, &fgd_stg);
			cliprdr_trace(formatDataRequest->connID, "source.virtual_descriptors.end", "hr=0x%08lx elapsed_ms=%llu",
				(unsigned long)result, (unsigned long long)(GetTickCount64() - started));

			if (FAILED(result))
			{
				IDataObject_Release(dataObj);
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}

			fgd = (FILEGROUPDESCRIPTORW *)GlobalLock(fgd_stg.hGlobal);
			if (fgd_stg.tymed != TYMED_HGLOBAL || !fgd ||
				GlobalSize(fgd_stg.hGlobal) < offsetof(FILEGROUPDESCRIPTORW, fgd) ||
				!wf_cliprdr_file_group_descriptor_size_valid(GlobalSize(fgd_stg.hGlobal), fgd->cItems))
			{
				if (fgd) GlobalUnlock(fgd_stg.hGlobal);
				ReleaseStgMedium(&fgd_stg);
				IDataObject_Release(dataObj);
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}

			clear_file_array(clipboard);

			/* Populate clipboard arrays directly from the file group descriptor */
			for (i = 0; i < fgd->cItems; i++)
			{
				if (wcsnlen(fgd->fgd[i].cFileName, MAX_PATH) == MAX_PATH)
					break;
				if (!wf_cliprdr_array_ensure_capacity(clipboard))
					break;

				/* Store file descriptor directly from the source */
				clipboard->fileDescriptor[clipboard->nFiles] =
					(FILEDESCRIPTORW *)calloc(1, sizeof(FILEDESCRIPTORW));
				if (!clipboard->fileDescriptor[clipboard->nFiles])
					break;
				*clipboard->fileDescriptor[clipboard->nFiles] = fgd->fgd[i];

				/* Store file name (just the name, not a full local path) */
				clipboard->file_names[clipboard->nFiles] = (LPWSTR)malloc(MAX_PATH * sizeof(WCHAR));
				if (clipboard->file_names[clipboard->nFiles])
				{
					wcsncpy_s(clipboard->file_names[clipboard->nFiles], MAX_PATH,
							   fgd->fgd[i].cFileName, wcslen(fgd->fgd[i].cFileName) + 1);
				}
				else
				{
					free(clipboard->fileDescriptor[clipboard->nFiles]);
					clipboard->fileDescriptor[clipboard->nFiles] = NULL;
					break;
				}

				if ((clipboard->fileDescriptor[clipboard->nFiles]->dwFileAttributes &
					 FILE_ATTRIBUTE_DIRECTORY) == 0)
				{
					clipboard->first_file_index = clipboard->nFiles;
				}

				clipboard->nFiles++;
			}

			BOOL complete = i == fgd->cItems;
			GlobalUnlock(fgd_stg.hGlobal);
			ReleaseStgMedium(&fgd_stg);
			if (!complete)
			{
				IDataObject_Release(dataObj);
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}
			goto resp;
		}

		dropFiles = (DROPFILES *)GlobalLock(stg_medium.hGlobal);

		if (!dropFiles)
		{
			GlobalUnlock(stg_medium.hGlobal);
			ReleaseStgMedium(&stg_medium);
			clipboard->nFiles = 0;
			goto resp;
		}

		clear_file_array(clipboard);

		cliprdr_trace(formatDataRequest->connID, "descriptors.enumerate.begin", "wide=%u", dropFiles->fWide);
		if (dropFiles->fWide)
		{
			/* dropFiles contains file names */
			for (wFileName = (WCHAR *)((char *)dropFiles + dropFiles->pFiles);
				 (len = wcslen(wFileName)) > 0; wFileName += len + 1)
			{
				wf_cliprdr_process_filename(clipboard, wFileName, wcslen(wFileName));
			}
		}
		else
		{
			char *p;
			for (p = (char *)((char *)dropFiles + dropFiles->pFiles); (len = strlen(p)) > 0;
				 p += len + 1, clipboard->nFiles++)
			{
				int cchWideChar;
				cchWideChar = MultiByteToWideChar(CP_ACP, MB_COMPOSITE, p, len, NULL, 0);
				wFileName = (LPWSTR)calloc(cchWideChar, sizeof(WCHAR));
				if (wFileName)
				{
					MultiByteToWideChar(CP_ACP, MB_COMPOSITE, p, len, wFileName, cchWideChar);
					wf_cliprdr_process_filename(clipboard, wFileName, cchWideChar);
					free(wFileName);
				}
				else
				{
					rc = ERROR_INTERNAL_ERROR;
					GlobalUnlock(stg_medium.hGlobal);
					ReleaseStgMedium(&stg_medium);
					goto exit;
				}
			}
		}

		GlobalUnlock(stg_medium.hGlobal);
		ReleaseStgMedium(&stg_medium);
		cliprdr_trace(formatDataRequest->connID, "descriptors.enumerate.end", "files=%llu elapsed_ms=%llu",
			(unsigned long long)clipboard->nFiles, (unsigned long long)(GetTickCount64() - started));
	resp:
		// size will not overflow, because size type is size_t (unsigned __int64)
		size = 4 + clipboard->nFiles * sizeof(FILEDESCRIPTORW);
		groupDsc = (FILEGROUPDESCRIPTORW *)malloc(size);

		if (groupDsc)
		{
			groupDsc->cItems = clipboard->nFiles;

			for (i = 0; i < clipboard->nFiles; i++)
			{
				if (clipboard->fileDescriptor[i])
					groupDsc->fgd[i] = *clipboard->fileDescriptor[i];
			}
			if (IsClipboardFormatAvailable(CF_HDROP) && sourceSequence == GetClipboardSequenceNumber())
			{
				mdesk_clipboard_source_snapshot(sourceSequence, (UINT32)clipboard->nFiles, clipboard->file_names);
				for (i = 0; i < clipboard->nFiles; i++)
					groupDsc->fgd[i].dwFlags |= FD_FILESIZE;
			}

			buff = groupDsc;
		}

		IDataObject_Release(dataObj);
		rc = sourceSequence == GetClipboardSequenceNumber() && buff ? ERROR_SUCCESS : ERROR_INTERNAL_ERROR;
		if (rc == ERROR_SUCCESS) clipboard->source_sequence = sourceSequence;
	}
	else
	{
		/* Ignore if other app is holding the clipboard */
		if (try_open_clipboard(clipboard->hwnd))
		{
			hClipdata = GetClipboardData(requestedFormatId);

			if (!hClipdata)
			{
				CloseClipboard();
				{
					rc = ERROR_INTERNAL_ERROR;
					goto exit;
				}
			}
			else
			{
				globlemem = (char *)GlobalLock(hClipdata);
				size = (int)GlobalSize(hClipdata);
				buff = malloc(size);
				if (buff)
				{
					CopyMemory(buff, globlemem, size);
					rc = ERROR_SUCCESS;
				}
				else
				{
					rc = ERROR_INTERNAL_ERROR;
				}
				GlobalUnlock(hClipdata);
				CloseClipboard();
			}
		}
		else
		{
			rc = ERROR_INTERNAL_ERROR;
		}
	}

exit:
	if (rc == ERROR_SUCCESS)
	{
		response.msgFlags = CB_RESPONSE_OK;
	}
	else
	{
		response.msgFlags = CB_RESPONSE_FAIL;
	}
	response.connID = formatDataRequest->connID;
	response.dataLen = size;
	response.requestedFormatData = (BYTE *)buff;
	cliprdr_trace(formatDataRequest->connID, "source.response.send", "format=%u flags=%u bytes=%llu elapsed_ms=%llu source_seq=%lu",
		requestedFormatId, response.msgFlags, (unsigned long long)size,
		(unsigned long long)(GetTickCount64() - started), sourceSequence);
	if (ERROR_SUCCESS != clipboard->context->ClientFormatDataResponse(clipboard->context, &response))
	{
		cliprdr_trace(formatDataRequest->connID, "source.response.send_failed", "format=%u", requestedFormatId);
		// CAUTION: if failed to send, server will wait a long time, default 30 seconds.
	}

	if (buff)
	{
		free(buff);
	}
	return rc;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_format_data_response(CliprdrClientContext *context,
									   const CLIPRDR_FORMAT_DATA_RESPONSE *formatDataResponse)
{
	UINT rc = ERROR_INTERNAL_ERROR;
	BYTE *data;
	HANDLE hMem;
	wfClipboard *clipboard;

	do
	{
		if (!context || !formatDataResponse)
		{
			rc = ERROR_INTERNAL_ERROR;
			break;
		}

		clipboard = (wfClipboard *)context->Custom;
		if (!clipboard)
		{
			rc = ERROR_INTERNAL_ERROR;
			break;
		}
		clipboard->hmem = NULL;
		clipboard->hmem_data_len = 0;
		cliprdr_trace(formatDataResponse->connID, "response.received", "flags=%u bytes=%u format=%u",
			formatDataResponse->msgFlags, formatDataResponse->dataLen, clipboard->requestedFormatId);

		if (formatDataResponse->msgFlags != CB_RESPONSE_OK)
		{
			// BOOL emptyRes = wf_do_empty_cliprdr((wfClipboard *)context->custom);
			// (void)emptyRes;
			rc = E_FAIL;
			break;
		}

		hMem = GlobalAlloc(GMEM_MOVEABLE, formatDataResponse->dataLen);
		if (!hMem)
		{
			rc = ERROR_INTERNAL_ERROR;
			break;
		}

		data = (BYTE *)GlobalLock(hMem);
		if (!data)
		{
			GlobalFree(hMem);
			rc = ERROR_INTERNAL_ERROR;
			break;
		}

		CopyMemory(data, formatDataResponse->requestedFormatData, formatDataResponse->dataLen);

		if (!GlobalUnlock(hMem) && GetLastError())
		{
			GlobalFree(hMem);
			rc = ERROR_INTERNAL_ERROR;
			break;
		}

		clipboard->hmem_data_len = formatDataResponse->dataLen;
		clipboard->hmem = hMem;
		rc = CHANNEL_RC_OK;
	} while (0);

	if (!SetEvent(clipboard->formatDataRespEvent))
	{
		// If failed to set event, set flag to indicate the event is received.
		DEBUG_CLIPRDR("wf_cliprdr_server_format_data_response(), SetEvent failed with 0x%x", GetLastError());
		clipboard->formatDataRespReceived = TRUE;
		rc = ERROR_INTERNAL_ERROR;
	}
	return rc;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_file_contents_request(CliprdrClientContext *context,
										const CLIPRDR_FILE_CONTENTS_REQUEST *fileContentsRequest)
{
	DWORD uSize = 0;
	BYTE *pData = NULL;
	HRESULT hRet = S_OK;
	FORMATETC vFormatEtc;
	LPDATAOBJECT pDataObj = NULL;
	STGMEDIUM vStgMedium;
	BOOL bIsStreamFile = TRUE;
	wfClipboard *clipboard;
	UINT rc = ERROR_INTERNAL_ERROR;
	UINT sRc;
	UINT32 cbRequested;

	if (!context || !fileContentsRequest)
	{
		return ERROR_INTERNAL_ERROR;
	}

	clipboard = (wfClipboard *)context->Custom;

	if (!clipboard)
	{
		return ERROR_INTERNAL_ERROR;
	}

	// If the clipboard is set by the instance, or the file descriptor is from remote,
	// we should not process the request.
	// Because this may be the following cases:
	// 1. `A` -> `B`, `C`
	// 2. Copy in `A`
	// 3. Copy in `B`
	// 4. Paste in `C`
	// In this case, `C` should not get the file content from `A`. The clipboard is set by `B`.
	//
	// Or
	// 1. `B` -> `A` -> `C`
	// 2. Copy in `A`
	// 2. Copy in `B`
	// 3. Paste in `C`
	// In this case, `C` should not get the file content from `A`. The clipboard is set by `B`.
	//
	// We can simply notify `C` to clear the clipboard when `A` received copy message from `B`,
	// if connections are in the same process.
	// But if connections are in different processes, it is not easy to notify the other process.
	// So we just ignore the request from `C` in this case.
	if (is_mdesk_file_clipboard(clipboard) || clipboard->source_sequence == 0 ||
		clipboard->source_sequence != GetClipboardSequenceNumber()) {
		rc = ERROR_INTERNAL_ERROR;
		goto exit;
	}

	if (fileContentsRequest->dwFlags != FILECONTENTS_SIZE &&
		(fileContentsRequest->dwFlags != FILECONTENTS_RANGE ||
		 fileContentsRequest->cbRequested > WF_CLIPRDR_READ_AHEAD_MAX_SIZE))
		goto exit;

	cbRequested = fileContentsRequest->cbRequested;
	if (fileContentsRequest->dwFlags == FILECONTENTS_SIZE)
		cbRequested = sizeof(UINT64);

	pData = (BYTE *)calloc(1, cbRequested);

	if (!pData)
	{
		rc = ERROR_INTERNAL_ERROR;
		goto exit;
	}

	hRet = OleGetClipboard(&pDataObj);

	if (FAILED(hRet))
	{
		printf("filecontents: get ole clipboard failed.\n");
		rc = ERROR_INTERNAL_ERROR;
		goto exit;
	}

	ZeroMemory(&vFormatEtc, sizeof(FORMATETC));
	ZeroMemory(&vStgMedium, sizeof(STGMEDIUM));
	vFormatEtc.cfFormat = RegisterClipboardFormat(CFSTR_FILECONTENTS);
	vFormatEtc.tymed = TYMED_ISTREAM;
	vFormatEtc.dwAspect = 1;
	vFormatEtc.lindex = fileContentsRequest->listIndex;
	vFormatEtc.ptd = NULL;

	if ((clipboard->source_stream_id != fileContentsRequest->streamId) || !clipboard->source_stream ||
		clipboard->source_stream_conn != fileContentsRequest->connID ||
		clipboard->source_stream_index != fileContentsRequest->listIndex)
	{
		LPENUMFORMATETC pEnumFormatEtc;
		ULONG CeltFetched;
		FORMATETC vFormatEtc2;

		clear_source_stream(clipboard);

		bIsStreamFile = FALSE;
		hRet = IDataObject_EnumFormatEtc(pDataObj, DATADIR_GET, &pEnumFormatEtc);

		if (hRet == S_OK)
		{
			do
			{
				hRet = IEnumFORMATETC_Next(pEnumFormatEtc, 1, &vFormatEtc2, &CeltFetched);

				if (hRet == S_OK)
				{
					if (vFormatEtc2.cfFormat == RegisterClipboardFormat(CFSTR_FILECONTENTS))
					{
						hRet = IDataObject_GetData(pDataObj, &vFormatEtc, &vStgMedium);

						if (hRet == S_OK && vStgMedium.tymed == TYMED_ISTREAM && vStgMedium.pstm)
						{
							clipboard->source_medium = vStgMedium;
							clipboard->source_stream = vStgMedium.pstm;
							clipboard->source_stream_id = fileContentsRequest->streamId;
							clipboard->source_stream_conn = fileContentsRequest->connID;
							clipboard->source_stream_index = fileContentsRequest->listIndex;
							clipboard->source_stream_offset = 0;
							bIsStreamFile = TRUE;
						}
						else if (SUCCEEDED(hRet))
						{
							ReleaseStgMedium(&vStgMedium);
							hRet = DV_E_TYMED;
						}

						wf_cliprdr_co_task_mem_free(vFormatEtc2.ptd);
						break;
					}
					wf_cliprdr_co_task_mem_free(vFormatEtc2.ptd);
				}
			} while (hRet == S_OK);
			IEnumFORMATETC_Release(pEnumFormatEtc);
		}
	}

	if (bIsStreamFile == TRUE)
	{
		if (fileContentsRequest->dwFlags == FILECONTENTS_SIZE)
		{
			STATSTG vStatStg;
			ZeroMemory(&vStatStg, sizeof(STATSTG));
			hRet = IStream_Stat(clipboard->source_stream, &vStatStg, STATFLAG_NONAME);

			if (hRet == S_OK)
			{
				*((UINT32 *)&pData[0]) = vStatStg.cbSize.LowPart;
				*((UINT32 *)&pData[4]) = vStatStg.cbSize.HighPart;
				uSize = cbRequested;
			}
		}
		else if (fileContentsRequest->dwFlags == FILECONTENTS_RANGE)
		{
			LARGE_INTEGER dlibMove;
			ULARGE_INTEGER dlibNewPosition;
			UINT64 requestedOffset =
				((UINT64)fileContentsRequest->nPositionHigh << 32) | fileContentsRequest->nPositionLow;

			if (clipboard->nFiles > 0 &&
				fileContentsRequest->listIndex == (UINT32)clipboard->first_file_index &&
				fileContentsRequest->nPositionLow == 0 &&
				fileContentsRequest->nPositionHigh == 0) {
				clipboard->context->HandleClipboardFiles(fileContentsRequest->connID, clipboard->nFiles, clipboard->file_names);
			}

			if (requestedOffset != clipboard->source_stream_offset)
			{
				dlibMove.HighPart = fileContentsRequest->nPositionHigh;
				dlibMove.LowPart = fileContentsRequest->nPositionLow;
				hRet = IStream_Seek(clipboard->source_stream, dlibMove, STREAM_SEEK_SET, &dlibNewPosition);
				if (SUCCEEDED(hRet))
					clipboard->source_stream_offset = dlibNewPosition.QuadPart;
			}

			if (SUCCEEDED(hRet))
			{
				hRet = IStream_Read(clipboard->source_stream, pData, cbRequested, (PULONG)&uSize);
				if (SUCCEEDED(hRet))
					clipboard->source_stream_offset += uSize;
			}
		}
	}
	else
	{
		if (fileContentsRequest->dwFlags == FILECONTENTS_SIZE)
		{
			if (clipboard->nFiles <= fileContentsRequest->listIndex)
			{
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}
			*((UINT32 *)&pData[0]) =
				clipboard->fileDescriptor[fileContentsRequest->listIndex]->nFileSizeLow;
			*((UINT32 *)&pData[4]) =
				clipboard->fileDescriptor[fileContentsRequest->listIndex]->nFileSizeHigh;
			uSize = cbRequested;
		}
		else if (fileContentsRequest->dwFlags == FILECONTENTS_RANGE)
		{
			BOOL bRet;
			if (clipboard->nFiles <= fileContentsRequest->listIndex)
			{
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}

			if (clipboard->nFiles > 0 &&
				fileContentsRequest->listIndex == (UINT32)clipboard->first_file_index &&
				fileContentsRequest->nPositionLow == 0 &&
				fileContentsRequest->nPositionHigh == 0) {
				clipboard->context->HandleClipboardFiles(fileContentsRequest->connID, clipboard->nFiles, clipboard->file_names);
			}
			bRet = wf_cliprdr_get_file_contents(
				clipboard->file_names[fileContentsRequest->listIndex], pData,
				fileContentsRequest->nPositionLow, fileContentsRequest->nPositionHigh, cbRequested,
				&uSize);

			if (bRet == FALSE)
			{
				printf("get file contents failed.\n");
				uSize = 0;
				rc = ERROR_INTERNAL_ERROR;
				goto exit;
			}
		}
	}

	if (bIsStreamFile && FAILED(hRet)) goto exit;
	rc = CHANNEL_RC_OK;
exit:

	if (pDataObj)
		IDataObject_Release(pDataObj);

	if (rc != CHANNEL_RC_OK) clear_source_stream(clipboard);

	if (rc != CHANNEL_RC_OK)
	{
		uSize = 0;
	}

	if (uSize == 0)
	{
		if (pData)
		{
			free(pData);
			pData = NULL;
		}
	}

	sRc =
		cliprdr_send_response_filecontents(
			clipboard,
			fileContentsRequest->connID,
			rc == CHANNEL_RC_OK ? CB_RESPONSE_OK : CB_RESPONSE_FAIL,
			fileContentsRequest->streamId,
			uSize,
			pData);

	if (pData)
	{
		free(pData);
	}

	// if (sRc != CHANNEL_RC_OK)
	//     return sRc;

	return rc;
}

/**
 * Function description
 *
 * @return 0 on success, otherwise a Win32 error code
 */
static UINT
wf_cliprdr_server_file_contents_response(CliprdrClientContext *context,
										 const CLIPRDR_FILE_CONTENTS_RESPONSE *fileContentsResponse)
{
	wfClipboard *clipboard = context ? (wfClipboard *)context->Custom : NULL;
	UINT rc = ERROR_INTERNAL_ERROR;
	if (!clipboard || !fileContentsResponse) return rc;
	AcquireSRWLockExclusive(&clipboard->req_response_lock);
	if (!clipboard->req_waiting || fileContentsResponse->connID != clipboard->req_conn ||
		fileContentsResponse->streamId != clipboard->req_serial)
	{
		ReleaseSRWLockExclusive(&clipboard->req_response_lock);
		return CHANNEL_RC_OK; /* Ignore late/foreign replies without waking a waiter. */
	}
	clipboard->req_waiting = FALSE;
	if (fileContentsResponse->msgFlags == CB_RESPONSE_OK &&
		fileContentsResponse->cbRequested <= clipboard->req_limit &&
		(fileContentsResponse->cbRequested == 0 || fileContentsResponse->requestedData))
	{
		clipboard->req_fdata = (char *)malloc(fileContentsResponse->cbRequested ? fileContentsResponse->cbRequested : 1);
		if (clipboard->req_fdata)
		{
			clipboard->req_fsize = fileContentsResponse->cbRequested;
			if (clipboard->req_fsize)
				CopyMemory(clipboard->req_fdata, fileContentsResponse->requestedData, clipboard->req_fsize);
			rc = CHANNEL_RC_OK;
		}
	}
	if (!SetEvent(clipboard->req_fevent)) clipboard->req_f_received = TRUE;
	ReleaseSRWLockExclusive(&clipboard->req_response_lock);
	return rc;
}

BOOL is_set_by_instance(wfClipboard *clipboard)
{
	if ((clipboard->hwnd && GetClipboardOwner() == clipboard->hwnd) ||
		(clipboard->data_obj && S_OK == OleIsCurrentClipboard(clipboard->data_obj))) {
		return TRUE;
	}
	return FALSE;
}

static BOOL is_mdesk_file_clipboard(wfClipboard *clipboard)
{
	return IsClipboardFormatAvailable(RegisterClipboardFormatW(MDESK_FILE_ORIGIN)) ||
		is_set_by_instance(clipboard);
}

BOOL is_file_descriptor_from_remote()
{
	UINT fsid = 0;
	if (IsClipboardFormatAvailable(CF_HDROP)) {
		return FALSE;
	}
	fsid = RegisterClipboardFormat(CFSTR_FILEDESCRIPTORW);
	if (IsClipboardFormatAvailable(fsid)) {
		/* Only consider it "from remote" if OUR instance (RustDesk) set the clipboard.
		 * This avoids blocking file descriptors from other sources like RDP,
		 * which also use CFSTR_FILEDESCRIPTORW without CF_HDROP. */
		return is_set_by_instance(&clipboard);
	}
	return FALSE;
}

BOOL wf_cliprdr_init(wfClipboard *clipboard, CliprdrClientContext *cliprdr)
{
	if (!clipboard || !cliprdr)
		return FALSE;

	clipboard->context = cliprdr;
	clipboard->sync = FALSE;
	clipboard->map_capacity = 32;
	clipboard->map_size = 0;
	clipboard->hUser32 = LoadLibraryA("user32.dll");
	clipboard->data_obj = NULL;
	clipboard->copied = FALSE;

	if (clipboard->hUser32)
	{
		clipboard->AddClipboardFormatListener = (fnAddClipboardFormatListener)GetProcAddress(
			clipboard->hUser32, "AddClipboardFormatListener");
		clipboard->RemoveClipboardFormatListener = (fnRemoveClipboardFormatListener)GetProcAddress(
			clipboard->hUser32, "RemoveClipboardFormatListener");
		clipboard->GetUpdatedClipboardFormats = (fnGetUpdatedClipboardFormats)GetProcAddress(
			clipboard->hUser32, "GetUpdatedClipboardFormats");
	}

	if (!(clipboard->hUser32 && clipboard->AddClipboardFormatListener &&
		  clipboard->RemoveClipboardFormatListener && clipboard->GetUpdatedClipboardFormats))
		clipboard->legacyApi = TRUE;

	if (!(clipboard->format_mappings =
			  (formatMapping *)calloc(clipboard->map_capacity, sizeof(formatMapping))))
		goto error;

	if (!(clipboard->formatDataRespEvent = CreateEvent(NULL, TRUE, FALSE, NULL)))
		goto error;
	clipboard->formatDataRespReceived = FALSE;

	if (!(clipboard->data_obj_mutex = CreateMutex(NULL, FALSE, "data_obj_mutex")))
		goto error;

	InitializeSRWLock(&clipboard->req_response_lock);
	clipboard->req_waiting = FALSE;
	if (!(clipboard->req_fevent = CreateEvent(NULL, TRUE, FALSE, NULL)))
		goto error;
	clipboard->req_f_received = FALSE;
	if (!(clipboard->req_fmutex = CreateMutex(NULL, FALSE, NULL)))
		goto error;

	if (!(clipboard->thread = CreateThread(NULL, 0, cliprdr_thread_func, clipboard, 0, NULL)))
		goto error;

	cliprdr->MonitorReady = wf_cliprdr_monitor_ready;
	cliprdr->ServerCapabilities = wf_cliprdr_server_capabilities;
	cliprdr->ServerFormatList = wf_cliprdr_server_format_list;
	cliprdr->ServerFormatListResponse = wf_cliprdr_server_format_list_response;
	cliprdr->ServerLockClipboardData = wf_cliprdr_server_lock_clipboard_data;
	cliprdr->ServerUnlockClipboardData = wf_cliprdr_server_unlock_clipboard_data;
	cliprdr->ServerFormatDataRequest = wf_cliprdr_server_format_data_request;
	cliprdr->ServerFormatDataResponse = wf_cliprdr_server_format_data_response;
	cliprdr->ServerFileContentsRequest = wf_cliprdr_server_file_contents_request;
	cliprdr->ServerFileContentsResponse = wf_cliprdr_server_file_contents_response;
	cliprdr->Custom = (void *)clipboard;
	return TRUE;
error:
	wf_cliprdr_uninit(clipboard, cliprdr);
	return FALSE;
}

BOOL wf_cliprdr_uninit(wfClipboard *clipboard, CliprdrClientContext *cliprdr)
{
	if (!clipboard || !cliprdr)
		return FALSE;

	clipboard->copied = FALSE;
	cliprdr->Custom = NULL;

	/* discard all contexts in clipboard */
	if (try_open_clipboard(clipboard->hwnd))
	{
		if (is_set_by_instance(clipboard) || is_file_descriptor_from_remote())
		{
			if (!EmptyClipboard())
			{
				DEBUG_CLIPRDR("EmptyClipboard failed with 0x%x", GetLastError());
			}
		}
		if (!CloseClipboard())
		{
			// critical error!!!
		}
	}
	else
	{
		DEBUG_CLIPRDR("OpenClipboard failed with 0x%x", GetLastError());
	}

	if (clipboard->hwnd)
		PostMessage(clipboard->hwnd, WM_QUIT, 0, 0);

	if (clipboard->thread)
	{
		WaitForSingleObject(clipboard->thread, INFINITE);
		CloseHandle(clipboard->thread);
	}

	if (clipboard->data_obj)
	{
		wf_destroy_file_obj(clipboard->data_obj);
		clipboard->data_obj = NULL;
	}

	if (clipboard->formatDataRespEvent)
		CloseHandle(clipboard->formatDataRespEvent);

	if (clipboard->data_obj_mutex)
		CloseHandle(clipboard->data_obj_mutex);

	if (clipboard->req_fevent)
		CloseHandle(clipboard->req_fevent);

	if (clipboard->req_fmutex)
		CloseHandle(clipboard->req_fmutex);

	clear_file_array(clipboard);
	clear_format_map(clipboard);
	free(clipboard->format_mappings);
	return TRUE;
}

wfClipboard clipboard;

BOOL init_cliprdr(CliprdrClientContext *context)
{
	return wf_cliprdr_init(&clipboard, context);
}

BOOL uninit_cliprdr(CliprdrClientContext *context)
{
	return wf_cliprdr_uninit(&clipboard, context);
}

BOOL empty_cliprdr(CliprdrClientContext *context, UINT32 connID)
{
    wfClipboard *cb = context ? (wfClipboard *)context->Custom : NULL;
    if (!connID) return TRUE;
    /* Do not inspect/release an apartment-owned IDataObject from CM. */
    return cb && cb->hwnd && PostMessage(cb->hwnd, WM_CLIPRDR_MESSAGE, OLE_EMPTYCLIPBOARD, connID);
}

BOOL wf_do_empty_cliprdr(wfClipboard *clipboard)
{
	BOOL rc = FALSE;
	ULONGLONG started = GetTickCount64();
	if (!clipboard)
	{
		return FALSE;
	}

	clipboard->copied = FALSE;

	cliprdr_trace(0, "cleanup.mutex.begin", "");
	if (WaitForSingleObject(clipboard->data_obj_mutex, INFINITE) != WAIT_OBJECT_0)
	{
		cliprdr_trace(0, "cleanup.mutex.failed", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
		return FALSE;
	}
	cliprdr_trace(0, "cleanup.mutex.acquired", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));

	do
	{
		if (clipboard->data_obj != NULL)
		{
			cliprdr_trace(0, "cleanup.object_release.begin", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
			wf_destroy_file_obj(clipboard->data_obj);
			clipboard->data_obj = NULL;
			cliprdr_trace(0, "cleanup.object_release.end", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
		}

		/* discard all contexts in clipboard */
		cliprdr_trace(0, "cleanup.open.begin", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
		if (!try_open_clipboard(clipboard->hwnd))
		{
			DEBUG_CLIPRDR("OpenClipboard failed with 0x%x", GetLastError());
			cliprdr_trace(0, "cleanup.open.failed", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
			rc = FALSE;
			break;
		}

		if (is_file_descriptor_from_remote())
		{
			cliprdr_trace(0, "cleanup.empty.begin", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
			if (!EmptyClipboard())
			{
				rc = FALSE;
			}
			cliprdr_trace(0, "cleanup.empty.end", "elapsed_ms=%llu", (unsigned long long)(GetTickCount64() - started));
		}

		if (!CloseClipboard())
		{
			// critical error!!!
		}
		rc = TRUE;
	} while (0);

	if (!ReleaseMutex(clipboard->data_obj_mutex))
	{
		// critical error!!!
	}
	return rc;
}
