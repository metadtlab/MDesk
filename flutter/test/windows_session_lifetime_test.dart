import 'package:flutter_hbb/models/windows_session_lifetime.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  final loginMs = DateTime.utc(2026, 10, 14, 6).millisecondsSinceEpoch;
  final weekMs = const Duration(days: 7).inMilliseconds;

  test('new desktop login has a fixed seven-day maximum', () {
    for (final remaining in [null, 604800, 2592000]) {
      expect(
          WindowsSessionLifetime.deadline(
            nowMs: loginMs,
            serverRemainingSeconds: remaining,
            newLogin: true,
          ),
          loginMs + weekMs);
    }
  });

  test('shorter server lifetime is respected, including an expired response',
      () {
    for (final remaining in [0, 60, 3600]) {
      expect(
          WindowsSessionLifetime.deadline(
            nowMs: loginMs,
            serverRemainingSeconds: remaining,
            newLogin: true,
          ),
          loginMs + remaining * 1000);
    }
  });

  test('repeated access-token rotations over a week cannot slide the deadline',
      () {
    var deadline = loginMs + weekMs;
    // Even if a server incorrectly returns another full week on every refresh.
    for (var hours = 2; hours < 168; hours += 2) {
      final now = loginMs + Duration(hours: hours).inMilliseconds;
      deadline = WindowsSessionLifetime.deadline(
        nowMs: now,
        serverRemainingSeconds: 604800,
        previousDeadlineMs: deadline,
        newLogin: false,
      );
      expect(deadline, loginMs + weekMs);
      expect(WindowsSessionLifetime.expired(deadline, now), isFalse);
    }
    expect(WindowsSessionLifetime.expired(deadline, loginMs + weekMs), isTrue);
  });

  test('refresh network delay cannot postpone the original deadline', () {
    final requestAt = loginMs + const Duration(hours: 2).inMilliseconds;
    final receivedAt = requestAt + const Duration(seconds: 8).inMilliseconds;
    expect(
        WindowsSessionLifetime.deadline(
          nowMs: receivedAt,
          serverRemainingSeconds: 604800 - 7200,
          previousDeadlineMs: loginMs + weekMs,
          newLogin: false,
        ),
        loginMs + weekMs);
  });

  test('a refresh missing expiry metadata preserves the stored deadline', () {
    expect(
        WindowsSessionLifetime.deadline(
          nowMs: loginMs + const Duration(days: 6).inMilliseconds,
          serverRemainingSeconds: null,
          previousDeadlineMs: loginMs + weekMs,
          newLogin: false,
        ),
        loginMs + weekMs);
  });

  test('explicit re-login starts a new period after the previous login expires',
      () {
    final newLoginMs = loginMs + const Duration(days: 8).inMilliseconds;
    expect(
        WindowsSessionLifetime.deadline(
          nowMs: newLoginMs,
          serverRemainingSeconds: 604800,
          previousDeadlineMs: loginMs + weekMs,
          newLogin: true,
        ),
        newLoginMs + weekMs);
  });

  test('an expired session cannot be revived by a delayed refresh response',
      () {
    final afterExpiry = loginMs + weekMs + 1;
    final deadline = WindowsSessionLifetime.deadline(
      nowMs: afterExpiry,
      serverRemainingSeconds: 604800,
      previousDeadlineMs: loginMs + weekMs,
      newLogin: false,
    );
    expect(WindowsSessionLifetime.expired(deadline, afterExpiry), isTrue);
  });
}
