import 'dart:async';

import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/user_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _UnusedFfi implements FFI {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw StateError('Membership check should not need FFI');
}

class _MembershipAccount extends UserModel {
  _MembershipAccount(FFI owner, Map<String, String> options)
      : super(WeakReference(owner),
            readLocalOption: (key) => options[key] ?? '');

  int refreshCalls = 0;
  String? assignedPlan;
  bool expiresOnRefresh = false;

  @override
  Future<void> refreshCurrentUser() async {
    refreshCalls++;
    if (expiresOnRefresh) {
      userName.value = '';
      membershipLevel.value = 'none';
    } else if (assignedPlan != null) {
      userName.value = 'account';
      membershipLevel.value = assignedPlan!;
    }
  }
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

  _MembershipAccount account({Map<String, String> options = const {}}) =>
      runZoned(
        () => _MembershipAccount(owner, options),
        zoneSpecification: ZoneSpecification(
          createPeriodicTimer: (self, parent, zone, duration, callback) {
            final timer = parent.createPeriodicTimer(zone, duration, callback);
            timers.add(timer);
            return timer;
          },
        ),
      );

  test('unassigned and missing membership are never converted to free', () {
    for (final json in [
      {'name': 'account', 'membership_level': 'none'},
      {'name': 'account'},
      {
        'user': {'name': 'account', 'membership_level': 'none'}
      },
    ]) {
      final payload = UserPayload.fromJson(json);
      expect(payload.membershipLevel, 'none');
      expect(UserPayload.fromJson(payload.toJson()).membershipLevel, 'none');
    }
  });

  test('logged-in unassigned account stays blocked after refresh', () async {
    final model = account()..userName.value = 'account';
    expect(model.hasRemotePlan, isFalse);
    expect(await model.ensureRemoteMembership(), isFalse);
    expect(model.refreshCalls, 1);
    expect(model.isLogin, isTrue);
  });

  test('existing free and paid plans keep remote access', () async {
    final model = account()..userName.value = 'account';
    for (final plan in [
      'free',
      'basic',
      'basic_agent',
      'standard',
      'premium',
      'enterprise'
    ]) {
      model.membershipLevel.value = plan;
      expect(await model.ensureRemoteMembership(), isTrue, reason: plan);
    }
    expect(model.refreshCalls, 0);
  });

  test('cached unassigned account is blocked before identity is restored',
      () async {
    final model = account(options: {
      'user_info': '{"name":"account","membership_level":"none"}',
    });
    expect(model.isLogin, isFalse);
    expect(model.hasLoginSession, isTrue);
    expect(await model.ensureRemoteMembership(), isFalse);
  });

  test('cached existing free contract remains usable during startup', () async {
    final model = account(options: {
      'user_info': '{"name":"account","membership_level":"free"}',
    });
    expect(model.hasRemotePlan, isTrue);
    expect(await model.ensureRemoteMembership(), isTrue);
    expect(model.refreshCalls, 0);
  });

  test('assignment enables remote without restarting and removal blocks it',
      () async {
    final model = account()
      ..userName.value = 'account'
      ..assignedPlan = 'basic_agent';
    expect(await model.ensureRemoteMembership(), isTrue);
    expect(model.isAgentOnly, isTrue);
    model.assignedPlan = null;
    model.membershipLevel.value = 'none';
    expect(await model.ensureRemoteMembership(), isFalse);
  });

  test('expired account cannot fall through to the anonymous workflow',
      () async {
    final model = account()
      ..userName.value = 'account'
      ..expiresOnRefresh = true;
    expect(await model.ensureRemoteMembership(), isFalse);
    expect(model.isLogin, isFalse);
  });

  test('anonymous support workflow remains separate from subscriptions',
      () async {
    final model = account();
    expect(model.hasLoginSession, isFalse);
    expect(await model.ensureRemoteMembership(), isTrue);
    expect(model.refreshCalls, 0);
  });
}
