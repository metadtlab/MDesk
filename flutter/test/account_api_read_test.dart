import 'dart:async';

import 'package:flutter_hbb/models/account_api_read.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  for (final status in [200, 403, 500]) {
    test('HTTP $status completes without refreshing or repeating the read',
        () async {
      var reads = 0;
      var recoveries = 0;
      final result = await readAccountApi<int>(
        accessToken: 'access',
        read: (_) async {
          reads++;
          return status;
        },
        isUnauthorized: (value) => value == 401,
        recover: () async {
          recoveries++;
        },
        currentAccessToken: () => 'access',
        isCurrent: () => true,
      );
      expect(result, status);
      expect(reads, 1);
      expect(recoveries, 0);
    });
  }

  test('retaining an account after failed refresh does not retry its old token',
      () async {
    final sent = <String>[];
    var recoveries = 0;
    final result = await readAccountApi<int>(
      accessToken: 'rejected',
      read: (token) async {
        sent.add(token);
        return 401;
      },
      isUnauthorized: (value) => value == 401,
      recover: () async {
        recoveries++;
      },
      currentAccessToken: () => 'rejected',
      isCurrent: () => true,
    );
    expect(result, 401);
    expect(sent, ['rejected']);
    expect(recoveries, 1);
  });

  for (final retryStatus in [200, 401]) {
    test(
        'rotated token retries only once, even when retry returns $retryStatus',
        () async {
      var token = 'old';
      var recoveries = 0;
      final sent = <String>[];
      final result = await readAccountApi<int>(
        accessToken: token,
        read: (value) async {
          sent.add(value);
          return value == 'old' ? 401 : retryStatus;
        },
        isUnauthorized: (value) => value == 401,
        recover: () async {
          recoveries++;
          token = 'new';
        },
        currentAccessToken: () => token,
        isCurrent: () => true,
      );
      expect(result, retryStatus);
      expect(sent, ['old', 'new']);
      expect(recoveries, 1);
    });
  }

  test('late 401 uses an already refreshed token without rotating it again',
      () async {
    final sent = <String>[];
    var recoveries = 0;
    expect(
        await readAccountApi<int>(
          accessToken: 'old',
          read: (token) async {
            sent.add(token);
            return token == 'old' ? 401 : 200;
          },
          isUnauthorized: (value) => value == 401,
          recover: () async {
            recoveries++;
          },
          currentAccessToken: () => 'new',
          isCurrent: () => true,
        ),
        200);
    expect(sent, ['old', 'new']);
    expect(recoveries, 0);
  });

  test('re-login during recovery never retries an old request under new login',
      () async {
    var current = true;
    var reads = 0;
    await readAccountApi<int>(
      accessToken: 'old',
      read: (_) async {
        reads++;
        return 401;
      },
      isUnauthorized: (value) => value == 401,
      recover: () async {
        current = false;
      },
      currentAccessToken: () => current ? 'old' : 'new-login',
      isCurrent: () => current,
    );
    expect(reads, 1);
  });

  test('a request from an old login never initiates recovery', () async {
    var recoveries = 0;
    await readAccountApi<int>(
      accessToken: 'old',
      read: (_) async => 401,
      isUnauthorized: (value) => value == 401,
      recover: () async {
        recoveries++;
      },
      currentAccessToken: () => 'new-login',
      isCurrent: () => false,
    );
    expect(recoveries, 0);
  });

  test('a hung list read times out without initiating another request',
      () async {
    var reads = 0;
    var recoveries = 0;
    final pending = Completer<int>();
    await expectLater(
        readAccountApi<int>(
          accessToken: 'access',
          read: (_) {
            reads++;
            return pending.future;
          },
          isUnauthorized: (value) => value == 401,
          recover: () async {
            recoveries++;
          },
          currentAccessToken: () => 'access',
          isCurrent: () => true,
          timeout: const Duration(milliseconds: 10),
        ),
        throwsA(isA<TimeoutException>()));
    pending.complete(200);
    expect(reads, 1);
    expect(recoveries, 0);
  });
}
