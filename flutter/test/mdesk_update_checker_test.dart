import 'dart:async';

import 'package:flutter_hbb/utils/mdesk_update_checker.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('Linux notices compare build numbers and full Debian rebuild stamps', () {
    String? check(String version) => mdeskLinuxUpdate({
          'platform': 'linux',
          'file_name': mdeskLinuxFilename,
          'package_version': version,
        }, '1.8.4.601+linux.20261211160843800191');
    expect(check('1.8.4.601+linux.20261211160843800191'), '');
    expect(check('1.8.4.601+linux.20261211160843800190'), '');
    expect(check('1.8.4.601+linux.20261211160843800192'),
        '1.8.4.601+linux.20261211160843800192');
    expect(check('1.8.4.602'), '1.8.4.602');
    expect(check('1.8.4.99'), '');
    expect(check('1.8.5'), '1.8.5');
    expect(check('1.7.9.900'), '');
    expect(check('broken'), isNull);
    expect(mdeskLinuxUpdate({'file_version': '9.9.9.999'}, '1.8.4'), isNull);
    expect(mdeskLinuxUpdate({
      'platform': 'linux',
      'file_name': 'MDesk_portable.exe',
      'package_version': '9.9.9.999',
    }, '1.8.4'), isNull);
  });

  testWidgets('finds a release published while the app stays open',
      (tester) async {
    var calls = 0;
    final results = <bool?>[];
    final checker = MDeskUpdateChecker(
      check: () async {
        final result = ++calls > 1;
        results.add(result);
        return result;
      },
      restoreSchedule: () async => fail('successful checks need no fallback'),
    );
    addTearDown(checker.dispose);
    checker.start();
    checker.start(); // Startup must not create duplicate polling loops.
    await tester.pump(const Duration(seconds: 3));
    expect(results, [false]);
    await tester.pump(const Duration(minutes: 15));
    expect(results, [false, true]);
    checker.dispose();
  });

  testWidgets('restores cached deadline on failure and checks again',
      (tester) async {
    var calls = 0;
    var restores = 0;
    final checker = MDeskUpdateChecker(
      check: () async => ++calls == 1 ? null : true,
      restoreSchedule: () async => restores++,
    );
    addTearDown(checker.dispose);
    checker.start();
    await tester.pump(const Duration(seconds: 3));
    expect(restores, 1);
    await tester.pump(const Duration(minutes: 15));
    expect(calls, 2);
    expect(restores, 1);
    checker.dispose();
  });

  testWidgets('hung check times out and does not prevent the next check',
      (tester) async {
    var calls = 0;
    var restores = 0;
    final hung = Completer<bool?>();
    final checker = MDeskUpdateChecker(
      check: () => ++calls == 1 ? hung.future : Future.value(true),
      restoreSchedule: () async => restores++,
    );
    addTearDown(checker.dispose);
    final first = checker.checkNow();
    await tester.pump(const Duration(seconds: 30));
    expect(await first, isNull);
    expect(restores, 1);
    expect(await checker.checkNow(), isTrue);
    expect(calls, 2);
    hung.complete(false);
    await tester.pump();
    expect(restores, 1);
  });

  testWidgets('manual and periodic checks share the in-flight request',
      (tester) async {
    var calls = 0;
    final response = Completer<bool?>();
    final checker = MDeskUpdateChecker(
      check: () {
        calls++;
        return response.future;
      },
      restoreSchedule: () async {},
    );
    addTearDown(checker.dispose);
    checker.start();
    final manual = checker.checkNow();
    await tester.pump(const Duration(seconds: 3));
    final anotherManual = checker.checkNow();
    expect(calls, 1);
    response.complete(true);
    expect(await manual, isTrue);
    expect(await anotherManual, isTrue);
    checker.dispose();
  });

  test('thrown request errors restore the schedule and allow retry', () async {
    var calls = 0;
    var restores = 0;
    final checker = MDeskUpdateChecker(
      check: () async {
        if (++calls == 1) throw StateError('network unavailable');
        return false;
      },
      restoreSchedule: () async => restores++,
    );
    addTearDown(checker.dispose);
    expect(await checker.checkNow(), isNull);
    expect(restores, 1);
    expect(await checker.checkNow(), isFalse);
  });

  testWidgets('dispose cancels startup and recurring checks', (tester) async {
    var calls = 0;
    final checker = MDeskUpdateChecker(
      check: () async {
        calls++;
        return false;
      },
      restoreSchedule: () async {},
    );
    checker.start();
    checker.dispose();
    await tester.pump(const Duration(hours: 1));
    expect(calls, 0);
  });
}
