import 'dart:typed_data';

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:url_launcher/url_launcher.dart';

Uri? _webUri(String? value) {
  if (value == null || value.contains(RegExp(r'[\s\\]'))) return null;
  final uri = Uri.tryParse(value);
  if (uri == null ||
      (uri.scheme != 'https' && uri.scheme != 'http') ||
      !uri.hasAuthority ||
      uri.host.isEmpty ||
      uri.authority.contains('@')) {
    return null;
  }
  return uri;
}

class NoticeBody extends StatefulWidget {
  const NoticeBody({super.key, required this.notice, required this.loadImage});
  final Map<String, dynamic> notice;
  final Future<Uint8List> Function(int) loadImage;

  @override
  State<NoticeBody> createState() => _NoticeBodyState();
}

class _NoticeBodyState extends State<NoticeBody> {
  static final _urlPattern =
      RegExp(r'''https?://[^\s<>"']+''', caseSensitive: false);
  final _taps = <Uri, TapGestureRecognizer>{};
  String? _error;

  Future<void> _open(Uri uri) async {
    try {
      if (await launchUrl(uri, mode: LaunchMode.externalApplication)) {
        if (mounted && _error != null) setState(() => _error = null);
        return;
      }
    } catch (_) {}
    if (mounted) setState(() => _error = '기본 브라우저에서 링크를 열 수 없습니다.');
  }

  Widget _paragraph(String text, TextStyle style) {
    final spans = <InlineSpan>[];
    var last = 0;
    for (final match in _urlPattern.allMatches(text)) {
      var address = match.group(0)!.replaceFirst(RegExp(r'[.,!?;:，。]+$'), '');
      if (address.endsWith(')') &&
          '('.allMatches(address).length < ')'.allMatches(address).length) {
        address = address.substring(0, address.length - 1);
      }
      final uri = _webUri(address);
      if (uri == null) continue;
      spans.add(TextSpan(text: text.substring(last, match.start)));
      final tap = _taps.putIfAbsent(
          uri, () => TapGestureRecognizer()..onTap = () => _open(uri));
      spans.add(TextSpan(
          text: address,
          style: const TextStyle(decoration: TextDecoration.underline),
          recognizer: tap,
          mouseCursor: SystemMouseCursors.click));
      last = match.start + address.length;
    }
    if (spans.isEmpty) return SelectableText(text, style: style);
    spans.add(TextSpan(text: text.substring(last)));
    return SelectionArea(
        child: Text.rich(TextSpan(style: style, children: spans)));
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final base = theme.textTheme.bodyLarge ?? const TextStyle(fontSize: 16);
    final children = <Widget>[];
    final blocks = widget.notice['blocks'];
    if (blocks is List) {
      for (final block in blocks.whereType<Map<String, dynamic>>()) {
        final text = block['text']?.toString() ?? '';
        final size = block['font_size'];
        final color = block['color']?.toString() ?? '';
        final rgb = RegExp(r'^#[0-9a-fA-F]{6}$').hasMatch(color)
            ? Color(int.parse('FF${color.substring(1)}', radix: 16))
            : null;
        final isLink = block['kind'] == 'link';
        final style = base.copyWith(
            fontSize: size is int && size >= 12 && size <= 40
                ? size.toDouble()
                : null,
            color: rgb ?? (isLink ? theme.colorScheme.primary : null));
        if (block['kind'] == 'image' && block['position'] is int) {
          final position = block['position'] as int;
          children.add(_NoticeImage(
              key: ValueKey(position),
              label: text,
              load: () => widget.loadImage(position)));
        } else if (isLink) {
          final uri = _webUri(block['url']?.toString());
          final label = text.isEmpty ? (uri?.toString() ?? '') : text;
          children.add(uri == null
              ? SelectableText(label, style: style)
              : Semantics(
                  link: true,
                  child: Tooltip(
                      message: uri.toString(),
                      child: TextButton(
                          onPressed: () => _open(uri),
                          style: TextButton.styleFrom(
                              alignment: Alignment.centerLeft,
                              padding:
                                  const EdgeInsets.symmetric(horizontal: 2)),
                          child: Text(label,
                              style: style.copyWith(
                                  decoration: TextDecoration.underline))))));
        } else if (block['kind'] == 'text') {
          children.add(_paragraph(text, style));
        }
      }
    }
    if (children.isEmpty) {
      children.add(_paragraph(widget.notice['body'] ?? '', base));
    }
    if (_error != null) {
      children
          .add(Text(_error!, style: TextStyle(color: theme.colorScheme.error)));
    }
    return Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
      for (var i = 0; i < children.length; i++) ...[
        if (i > 0) const SizedBox(height: 10),
        children[i]
      ]
    ]);
  }

  @override
  void dispose() {
    for (final tap in _taps.values) {
      tap.dispose();
    }
    super.dispose();
  }
}

class _NoticeImage extends StatefulWidget {
  const _NoticeImage({super.key, required this.label, required this.load});
  final String label;
  final Future<Uint8List> Function() load;
  @override
  State<_NoticeImage> createState() => _NoticeImageState();
}

class _NoticeImageState extends State<_NoticeImage> {
  late Future<Uint8List> _bytes = widget.load();
  Widget _retry() => TextButton.icon(
      onPressed: () => setState(() => _bytes = widget.load()),
      icon: const Icon(Icons.refresh),
      label: Text(
          widget.label.isEmpty ? '이미지 다시 불러오기' : '${widget.label} · 다시 불러오기'));

  @override
  Widget build(BuildContext context) => FutureBuilder<Uint8List>(
      future: _bytes,
      builder: (context, data) {
        if (data.hasError) return _retry();
        if (!data.hasData) {
          return const LinearProgressIndicator(semanticsLabel: '이미지 불러오는 중');
        }
        return Image.memory(data.data!,
            fit: BoxFit.contain,
            semanticLabel: widget.label.isEmpty ? '공지 이미지' : widget.label,
            errorBuilder: (_, __, ___) => _retry());
      });
}
