import 'dart:async';
import 'dart:io';

import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/user_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _UnusedFfi implements FFI {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw StateError('Windows account retention should not need FFI');
}

class _AccountModel extends UserModel {
  _AccountModel(FFI owner,
      {DateTime Function()? now, Map<String, String> localOptions = const {}})
      : super(WeakReference(owner),
            now: now, readLocalOption: (key) => localOptions[key] ?? '');

  int? deadlineMs;
  @override
  int? get loginSessionExpiresAtMs => deadlineMs;

  TokenRefreshResult refreshResult = TokenRefreshResult.rejected;
  int refreshCalls = 0;
  int resetCalls = 0;

  @override
  Future<TokenRefreshResult> refreshAccessToken({
    bool force = false,
    String? expectedOrigin,
    int? expectedGeneration,
  }) async {
    refreshCalls++;
    return refreshResult;
  }

  @override
  Future<void> reset({bool resetOther = false}) async {
    resetCalls++;
    deadlineMs = null;
    userName.value = '';
  }
}

void main() {
  group('Windows account retention', () {
    final timers = <Timer>[];
    late FFI owner;

    setUp(() {
      owner = _UnusedFfi();
    });

    tearDown(() {
      for (final timer in timers) {
        timer.cancel();
      }
      timers.clear();
    });

    _AccountModel account(
            {DateTime Function()? now,
            bool loggedIn = true,
            Map<String, String> localOptions = const {}}) =>
        runZoned(
          () => _AccountModel(owner, now: now, localOptions: localOptions)
            ..userName.value = loggedIn ? 'alice' : '',
          zoneSpecification: ZoneSpecification(
            createPeriodicTimer: (self, parent, zone, duration, callback) {
              final timer =
                  parent.createPeriodicTimer(zone, duration, callback);
              timers.add(timer);
              return timer;
            },
          ),
        );

    test('registered-only host skips account refresh on startup and resume',
        () async {
      final model = account(loggedIn: false, localOptions: {
        'registered_remote_users': '[{"id":"operator"}]',
      });
      expect(model.hasLoginSession, isFalse);
      await model.refreshCurrentUser();
      await model.refreshCurrentUser();
      expect(model.isLogin, isFalse);
      expect(model.refreshCalls, 0);
      expect(model.resetCalls, 0);
      expect(refreshingUser, isFalse);
      expect(model.authenticationError.value, isEmpty);
      expect(model.networkError.value, isEmpty);
    });

    test('signed-out host ignores stale account failure callbacks', () async {
      final model = account(loggedIn: false)
        ..refreshResult = TokenRefreshResult.notConfigured;
      model.reportAuthenticationRequired();
      expect(model.authenticationError.value, isEmpty);
      expect(await model.recoverUnauthorized(), isFalse);
      expect(model.refreshCalls, 0);
      expect(model.resetCalls, 0);
      expect(model.authenticationError.value, isEmpty);
      expect(model.networkError.value, isEmpty);
    });

    test('an orphaned deadline is not a logged-in session', () async {
      final now = DateTime.utc(2026, 10, 20);
      final model = account(loggedIn: false, now: () => now)
        ..deadlineMs = now.millisecondsSinceEpoch;
      expect(await model.checkLoginSession(), isTrue);
      expect(model.resetCalls, 0);
      expect(model.authenticationError.value, isEmpty);
    });

    for (final key in ['access_token', 'refresh_token', 'user_info']) {
      test('saved $key counts as a session before username restoration', () {
        final model = account(loggedIn: false, localOptions: {
          key: key == 'user_info' ? '{"name":"alice"}' : 'saved-credential',
        });
        expect(model.isLogin, isFalse);
        expect(model.hasLoginSession, isTrue);
        model.reportAuthenticationRequired();
        expect(model.authenticationError.value, contains('다시 로그인'));
      });
    }

    test('connection checks retain login without calling the server', () async {
      final model = account();
      expect(await model.checkLoginSession(), isTrue);
      expect(model.userName.value, 'alice');
      expect(model.refreshCalls, 0);
      expect(model.resetCalls, 0);
    });

    test('seven-day deadline signs out offline, but not one millisecond before',
        () async {
      final loginAt = DateTime.utc(2026, 10, 14, 6);
      final deadline = loginAt.add(const Duration(days: 7));
      var now = deadline.subtract(const Duration(milliseconds: 1));
      final model = account(now: () => now)
        ..deadlineMs = deadline.millisecondsSinceEpoch;
      expect(await model.checkLoginSession(), isTrue);
      expect(model.resetCalls, 0);
      now = deadline;
      expect(await model.checkLoginSession(), isFalse);
      expect(model.isLogin, isFalse);
      expect(model.resetCalls, 1);
      expect(model.refreshCalls, 0);
      // An already cleared session does not repeatedly reset on the next poll.
      expect(await model.checkLoginSession(), isTrue);
      expect(model.resetCalls, 1);
    });

    test('expired session cannot be recovered even if refresh would succeed',
        () async {
      final now = DateTime.utc(2026, 10, 21, 6);
      final model = account(now: () => now)
        ..deadlineMs = now.millisecondsSinceEpoch
        ..refreshResult = TokenRefreshResult.success;
      expect(await model.recoverUnauthorized(), isFalse);
      expect(model.isLogin, isFalse);
      expect(model.resetCalls, 1);
      expect(model.refreshCalls, 0);
    });

    test('startup or resume clears an expired login before calling user API',
        () async {
      final now = DateTime.utc(2026, 10, 22, 6);
      final model = account(now: () => now)
        ..deadlineMs =
            now.subtract(const Duration(days: 1)).millisecondsSinceEpoch;
      await model.refreshCurrentUser();
      expect(model.isLogin, isFalse);
      expect(model.resetCalls, 1);
      expect(model.refreshCalls, 0);
    });

    for (final result in TokenRefreshResult.values) {
      test('unauthorized recovery retains login after ${result.name}',
          () async {
        final model = account()..refreshResult = result;
        expect(await model.recoverUnauthorized(), isTrue);
        expect(model.refreshCalls, 1);
        expect(model.resetCalls, 0);
        expect(model.userName.value, 'alice');
        expect(model.authenticationError.value.isEmpty,
            result == TokenRefreshResult.success);
        if (result == TokenRefreshResult.rejected ||
            result == TokenRefreshResult.notConfigured) {
          expect(model.networkError.value, isNotEmpty);
        }
      });
    }

    test('a later successful refresh clears the retained-account warning',
        () async {
      final model = account();
      await model.recoverUnauthorized();
      expect(model.authenticationError.value, contains('다시 로그인'));
      model.refreshResult = TokenRefreshResult.success;
      await model.recoverUnauthorized();
      expect(model.authenticationError.value, isEmpty);
      expect(model.networkError.value, isEmpty);
      expect(model.isLogin, isTrue);
      expect(model.resetCalls, 0);
    });

    test('an explicit account reset still signs out', () async {
      final model = account();
      await model.recoverUnauthorized();
      await model.reset(resetOther: true);
      expect(model.resetCalls, 1);
      expect(model.isLogin, isFalse);
    });
  }, skip: !Platform.isWindows);
}
