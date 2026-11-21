import 'dart:async';

import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/user_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _UnusedFfi implements FFI {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw StateError('Membership policy should not need FFI');
}

void main() {
  final timers = <Timer>[];
  late FFI owner;

  setUp(() => owner = _UnusedFfi());
  tearDown(() {
    for (final timer in timers) {
      timer.cancel();
    }
    timers.clear();
  });

  UserModel account({Map<String, String> localOptions = const {}}) => runZoned(
        () => UserModel(WeakReference(owner),
            readLocalOption: (key) => localOptions[key] ?? ''),
        zoneSpecification: ZoneSpecification(
          createPeriodicTimer: (self, parent, zone, duration, callback) {
            final timer = parent.createPeriodicTimer(zone, duration, callback);
            timers.add(timer);
            return timer;
          },
        ),
      );

  test('login and userInfo payloads retain the agent-only plan in the cache',
      () {
    for (final json in [
      {
        'user': {'name': 'agent', 'membership_level': 'basic_agent'}
      },
      {'username': 'agent', 'membership_level': 'basic_agent'},
    ]) {
      final user = UserPayload.fromJson(json);
      expect(user.membershipLevel, 'basic_agent');
      expect(
          UserPayload.fromJson(user.toJson()).membershipLevel, 'basic_agent');
    }
  });

  test('agent-only subscription overrides any saved mode', () {
    final model = account()..membershipLevel.value = 'basic_agent';
    expect(model.isAgentOnly, isTrue);
    for (final mode in ['', 'legacy', 'agent', 'unknown']) {
      expect(model.userExperienceMode(mode), kUserExperienceModeAgent);
    }
  });

  test('ordinary plans keep the selected mode and do not restrict settings',
      () {
    final model = account();
    for (final plan in ['free', 'basic', 'standard', 'premium', 'enterprise']) {
      model.membershipLevel.value = plan;
      expect(model.isAgentOnly, isFalse, reason: plan);
      expect(model.userExperienceMode('legacy'), kUserExperienceModeLegacy);
      expect(model.userExperienceMode('agent'), kUserExperienceModeAgent);
    }
  });

  test('cached agent subscription applies before startup refresh completes',
      () {
    final model = account(localOptions: {
      'user_info': '{"name":"agent","membership_level":"basic_agent"}',
    });
    expect(model.isLogin, isFalse);
    expect(model.isAgentOnly, isTrue);
    expect(model.userExperienceMode('legacy'), kUserExperienceModeAgent);
    model.userName.value = 'agent';
    model.membershipLevel.value = 'basic';
    expect(model.isAgentOnly, isFalse);
    expect(model.userExperienceMode('legacy'), kUserExperienceModeLegacy);
  });

  test('subscription changes and logout release the restriction', () {
    final options = <String, String>{};
    final model = account(localOptions: options)..userName.value = 'agent';
    model.membershipLevel.value = 'basic_agent';
    expect(model.isAgentOnly, isTrue);
    model.membershipLevel.value = 'basic';
    expect(model.isAgentOnly, isFalse);
    model.membershipLevel.value = 'basic_agent';
    expect(model.isAgentOnly, isTrue);
    model.userName.value = '';
    model.membershipLevel.value = 'free';
    expect(model.isAgentOnly, isFalse);
  });

  test('missing or malformed cached accounts preserve the local preference',
      () {
    for (final cached in ['', 'not-json', '{}', '[]']) {
      final model = account(localOptions: {'user_info': cached});
      expect(model.isAgentOnly, isFalse);
      expect(model.userExperienceMode('legacy'), kUserExperienceModeLegacy);
    }
  });
}
