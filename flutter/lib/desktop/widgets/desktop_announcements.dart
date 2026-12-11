import 'dart:async';
import 'dart:typed_data';
import 'package:flutter/material.dart';
import 'package:window_manager/window_manager.dart';
import 'notice_body.dart';

class DesktopAnnouncements extends StatefulWidget {
  const DesktopAnnouncements(
      {super.key,
      required this.account,
      required this.load,
      required this.hide,
      required this.loadImage,
      required this.child});
  final String account;
  final Future<Map<String, dynamic>> Function(String) load;
  final Future<void> Function(String, int, String) hide;
  final Future<Uint8List> Function(String, int, int) loadImage;
  final Widget child;

  @override
  State<DesktopAnnouncements> createState() => _DesktopAnnouncementsState();
}

class _DesktopAnnouncementsState extends State<DesktopAnnouncements>
    with WidgetsBindingObserver, WindowListener {
  final _seen = <int>{};
  Map<String, dynamic>? _notice;
  String _day = '';
  bool _checked = false;
  bool _saving = false;
  bool _foreground = true;
  bool _validated = false;
  String? _error;
  int _accountGeneration = 0;
  int _request = 0;
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    final binding = WidgetsBinding.instance;
    binding.addObserver(this);
    windowManager.addListener(this);
    _foreground = binding.lifecycleState == null ||
        binding.lifecycleState == AppLifecycleState.resumed;
    _refresh();
  }

  @override
  void didUpdateWidget(DesktopAnnouncements oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.account == widget.account) return;
    _accountGeneration++;
    _seen.clear();
    _notice = null;
    _day = '';
    _checked = _saving = _validated = false;
    _error = null;
    _refresh();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _setForeground(state == AppLifecycleState.resumed);
  }

  @override
  void onWindowFocus() => _setForeground(true);
  @override
  void onWindowBlur() => _setForeground(false);
  @override
  void onWindowMinimize() => _setForeground(false);
  @override
  void onWindowRestore() => _setForeground(true);

  void _setForeground(bool value) {
    if (!mounted || _foreground == value) return;
    setState(() {
      _foreground = value;
      _validated = false;
    });
    _refresh();
  }

  Future<void> _refresh() async {
    final request = ++_request;
    _timer?.cancel();
    if (!_foreground || widget.account.isEmpty) return;
    try {
      final response = await widget.load(widget.account);
      if (!mounted || request != _request) return;
      final day = response['today'] as String? ?? '';
      final items =
          (response['notices'] as List).whereType<Map<String, dynamic>>();
      setState(() {
        final newDay = day.isNotEmpty && day != _day;
        if (newDay) {
          _day = day;
          _seen.clear();
        }
        final next = items
            .where((item) =>
                item['id'] is int &&
                !_seen.contains(item['id']) &&
                item['title'] is String &&
                item['body'] is String &&
                item['withdrawn'] != true)
            .firstOrNull;
        if (newDay || _notice?['id'] != next?['id']) {
          _checked = _saving = false;
          _error = null;
        }
        _notice = next;
        _validated = true;
      });
    } catch (_) {
      if (mounted && request == _request) setState(() => _validated = false);
    } finally {
      if (mounted && request == _request) {
        _timer = Timer(
            _notice == null
                ? const Duration(minutes: 1)
                : const Duration(seconds: 5),
            _refresh);
      }
    }
  }

  Future<void> _confirm(int id) async {
    if (_saving) return;
    final generation = _accountGeneration;
    final day = _day;
    if (_checked) {
      setState(() {
        _saving = true;
        _error = null;
      });
      try {
        await widget.hide(widget.account, id, day);
      } catch (_) {
        if (mounted &&
            generation == _accountGeneration &&
            _day == day &&
            _notice?['id'] == id) {
          setState(() {
            _saving = false;
            _error = '숨김 설정을 저장할 수 없습니다. 다시 시도해주세요.';
          });
          _refresh();
        }
        return;
      }
    }
    if (!mounted ||
        generation != _accountGeneration ||
        _day != day ||
        _notice?['id'] != id) {
      return;
    }
    setState(() {
      _seen.add(id);
      _notice = null;
      _validated = false;
      _checked = _saving = false;
      _error = null;
    });
    // A notice that was next in the last response may already be withdrawn.
    _refresh();
  }

  @override
  Widget build(BuildContext context) {
    final notice = _validated ? _notice : null;
    return Stack(fit: StackFit.expand, children: [
      ExcludeFocus(
          excluding: notice != null,
          child:
              ExcludeSemantics(excluding: notice != null, child: widget.child)),
      if (notice != null) ...[
        const ModalBarrier(dismissible: false, color: Colors.black54),
        Center(
            child: Dialog(
                insetPadding:
                    const EdgeInsets.symmetric(horizontal: 18, vertical: 14),
                child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 500),
                  child: SingleChildScrollView(
                      padding: const EdgeInsets.all(24),
                      child: Column(
                          mainAxisSize: MainAxisSize.min,
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text('공지사항',
                                style: TextStyle(
                                    color:
                                        Theme.of(context).colorScheme.primary,
                                    fontWeight: FontWeight.bold)),
                            const SizedBox(height: 10),
                            Semantics(
                                header: true,
                                liveRegion: true,
                                child: Text(notice['title'],
                                    style: Theme.of(context)
                                        .textTheme
                                        .headlineSmall)),
                            const SizedBox(height: 14),
                            NoticeBody(
                              key:
                                  ValueKey('${widget.account}/${notice['id']}'),
                              notice: notice,
                              loadImage: (position) => widget.loadImage(
                                  widget.account, notice['id'], position),
                            ),
                            const SizedBox(height: 16),
                            CheckboxListTile(
                                contentPadding: EdgeInsets.zero,
                                controlAffinity:
                                    ListTileControlAffinity.leading,
                                title: const Text('오늘 하루 다시 보지 않기'),
                                value: _checked,
                                onChanged: _saving
                                    ? null
                                    : (value) => setState(
                                        () => _checked = value == true)),
                            if (_error != null)
                              Text(_error!,
                                  style: TextStyle(
                                      color:
                                          Theme.of(context).colorScheme.error)),
                            Align(
                                alignment: Alignment.centerRight,
                                child: FilledButton(
                                    onPressed: _saving
                                        ? null
                                        : () => _confirm(notice['id']),
                                    child: Text(_saving ? '저장 중' : '확인'))),
                          ])),
                ))),
      ],
    ]);
  }

  @override
  void dispose() {
    _timer?.cancel();
    windowManager.removeListener(this);
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }
}
