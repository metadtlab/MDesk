import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/desktop_announcements.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  final rows = [
    for (final id in [1, 2]) {'id': id, 'title': '공지 $id', 'body': '본문 $id'}
  ];
  Map<String, dynamic> feed(Iterable<Map<String, dynamic>> items) =>
      {'today': '2026-11-22', 'notices': items.toList()};
  Widget mainWindow(Future<Map<String, dynamic>> Function(String) load) =>
      MaterialApp(
          home: DesktopAnnouncements(
              account: 'user',
              load: load,
              loadImage: (_, __, ___) => throw StateError('unexpected image'),
              hide: (_, __, ___) async {},
              child: const Scaffold(body: Text('메인'))));

  testWidgets('does not promote a withdrawn queued notice even for one frame',
      (tester) async {
    final lookup = Completer<Map<String, dynamic>>();
    var calls = 0;
    await tester.pumpWidget(mainWindow(
        (_) => ++calls == 1 ? Future.value(feed(rows)) : lookup.future));
    await tester.pumpAndSettle();
    expect(find.text('공지 1'), findsOneWidget);
    await tester.tap(find.text('확인'));
    await tester.pump();
    expect(find.text('공지 2'), findsNothing);
    expect(calls, 2);
    lookup.complete(feed(rows.take(1)));
    await tester.pumpAndSettle();
    expect(find.text('공지 2'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets(
      'resume ignores an older poll and keeps withdrawn notices off screen on failure',
      (tester) async {
    final oldPoll = Completer<Map<String, dynamic>>();
    final resumedPoll = Completer<Map<String, dynamic>>();
    final responses = [
      Future.value(feed(rows)),
      oldPoll.future,
      resumedPoll.future
    ];
    await tester.pumpWidget(mainWindow((_) => responses.removeAt(0)));
    await tester.pumpAndSettle();
    expect(find.text('공지 1'), findsOneWidget);
    await tester.pump(const Duration(minutes: 1));
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await tester.pump();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    oldPoll.complete(feed(rows));
    await tester.pump();
    expect(find.text('공지 1'), findsNothing);
    resumedPoll.completeError(StateError('offline'));
    await tester.pumpAndSettle();
    expect(find.text('공지 1'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('withdrawal dismisses a notice in the open main window',
      (tester) async {
    var active = true;
    await tester.pumpWidget(mainWindow((_) async => feed(active ? rows : [])));
    await tester.pumpAndSettle();
    expect(find.text('공지 1'), findsOneWidget);
    active = false;
    await tester.pump(const Duration(seconds: 5));
    await tester.pump();
    expect(find.text('공지 1'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('daily notice queue, suppression, rollover and account switch',
      (tester) async {
    var day = '2026-11-22';
    var account = 'operator';
    var fetches = 0;
    final hidden = <String>{};
    final notices = [
      for (final id in [1, 2]) {'id': id, 'title': '공지 $id', 'body': '본문 $id'}
    ];
    Future<Map<String, dynamic>> load(String user) async {
      fetches++;
      return {
        'today': day,
        'notices': user == 'operator'
            ? notices
                .where((n) => !hidden.contains('$user/$day/${n['id']}'))
                .toList()
            : []
      };
    }

    Future<void> mount() async {
      await tester.pumpWidget(MaterialApp(
          home: DesktopAnnouncements(
              account: account,
              load: load,
              loadImage: (_, __, ___) => throw StateError('unexpected image'),
              hide: (user, id, date) async {
                hidden.add('$user/$date/$id');
              },
              child: const Scaffold(body: Text('메인')))));
      await tester.pumpAndSettle();
    }

    await mount();
    expect(find.text('공지 1'), findsOneWidget);
    await tester.tap(find.text('오늘 하루 다시 보지 않기'));
    await tester.tap(find.text('확인'));
    await tester.pumpAndSettle();
    expect(hidden, {'operator/2026-11-22/1'});
    expect(find.text('공지 2'), findsOneWidget);
    await tester.tap(find.text('확인'));
    await tester.pumpAndSettle();
    await tester.pump(const Duration(minutes: 1));
    await tester.pump();
    expect(find.text('공지 2'), findsNothing);
    expect(fetches, greaterThan(1));
    await tester.pumpWidget(const SizedBox());
    await mount();
    expect(find.text('공지 1'), findsNothing);
    expect(find.text('공지 2'), findsOneWidget);
    day = '2026-11-23';
    await tester.pump(const Duration(minutes: 1));
    await tester.pump();
    expect(find.text('공지 1'), findsOneWidget);
    account = 'other';
    await mount();
    expect(find.text('공지 1'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });
}
