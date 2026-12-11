import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/notice_body.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:url_launcher_platform_interface/url_launcher_platform_interface.dart';

class _Browser extends UrlLauncherPlatform {
  @override
  Null get linkDelegate => null;
  final urls = <String>[];
  final modes = <PreferredLaunchMode>[];
  @override
  Future<bool> launchUrl(String url, LaunchOptions options) async {
    urls.add(url);
    modes.add(options.mode);
    return true;
  }
}

void main() {
  testWidgets(
      'renders ordered styles and a private image; both link forms request the external browser',
      (tester) async {
    final oldPlatform = UrlLauncherPlatform.instance;
    final browser = _Browser();
    UrlLauncherPlatform.instance = browser;
    addTearDown(() => UrlLauncherPlatform.instance = oldPlatform);
    var requests = 0;
    const inlineUrl = 'https://example.com/news';
    Future<void> show() => tester.pumpWidget(MaterialApp(
            home: Scaffold(
                body: Center(
                    child: NoticeBody(
          notice: {
            'body': 'legacy fallback',
            'blocks': [
              {
                'kind': 'text',
                'text': '안내문',
                'font_size': 28,
                'color': '#1965aa'
              },
              {'kind': 'image', 'position': 1, 'text': '회사 로고'},
              {
                'kind': 'link',
                'text': '자세히 보기',
                'url': 'https://example.com/help',
                'font_size': 20,
                'color': '#aa1122'
              },
              {'kind': 'text', 'text': inlineUrl},
            ]
          },
          loadImage: (position) async {
            expect(position, 1);
            requests++;
            return base64Decode(
                'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a0ZkAAAAASUVORK5CYII=');
          },
        )))));
    await show();
    await tester.pump();
    final paragraph = tester.widget<SelectableText>(find.byType(SelectableText));
    expect(paragraph.style!.fontSize, 28);
    expect(paragraph.style!.color, const Color(0xff1965aa));
    expect(tester.widget<Image>(find.byType(Image)).semanticLabel, '회사 로고');
    expect(tester.getTopLeft(find.text('안내문')).dy,
        lessThan(tester.getTopLeft(find.byType(Image)).dy));
    await show();
    await tester.pump();
    expect(requests, 1);
    expect(tester.widget<Text>(find.text('자세히 보기')).style!.color,
        const Color(0xffaa1122));
    await tester.tap(find.text('자세히 보기'));
    await tester.pump();
    await tester.tap(find.text(inlineUrl, findRichText: true).last);
    await tester.pump();
    expect(browser.urls, ['https://example.com/help', inlineUrl]);
    expect(
        browser.modes, everyElement(PreferredLaunchMode.externalApplication));
  });
}
