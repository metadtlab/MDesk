import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/utils/update_grace_period.dart';

void main() {
  test('current November release becomes due on November 16 in Korea', () {
    // 2026-11-05T14:51:54Z = November 5 at 23:51:54 in Korea.
    final localRelease = DateTime(2026, 11, 5, 23, 51, 54);
    expect(
        calculateMDeskAutomaticUpdateAt(localRelease), DateTime(2026, 11, 16));
  });

  test('new releases cannot postpone an outstanding update', () {
    final originalDeadline = DateTime(2026, 11, 1);
    var deadline = originalDeadline;
    for (final releaseDay in [1, 5, 8, 15]) {
      deadline = resolveMDeskAutomaticUpdateAt(
        DateTime(2026, 11, releaseDay),
        pendingDeadline: deadline,
      );
      expect(deadline, originalDeadline);
    }
    expect(
      isMDeskAutomaticUpdateDue(deadline, now: DateTime(2026, 11, 15)),
      isTrue,
    );
  });

  test('server release date can shorten a first-detection fallback deadline',
      () {
    expect(
      resolveMDeskAutomaticUpdateAt(DateTime(2026, 11, 5),
          pendingDeadline: DateTime(2026, 11, 20)),
      DateTime(2026, 11, 16),
    );
  });

  test('a completed update allows the next release its own grace period', () {
    expect(resolveMDeskAutomaticUpdateAt(DateTime(2026, 11, 15)),
        DateTime(2026, 11, 26));
  });

  test('schedules update at midnight after the tenth grace day', () {
    final releasedAt = DateTime(2026, 8, 19, 15, 30);

    final updateAt = calculateMDeskAutomaticUpdateAt(releasedAt);

    expect(updateAt, DateTime(2026, 8, 30));
  });

  test('handles month boundaries using local calendar days', () {
    final releasedAt = DateTime(2026, 1, 27, 23, 59);

    final updateAt = calculateMDeskAutomaticUpdateAt(releasedAt);

    expect(updateAt, DateTime(2026, 2, 7));
  });

  test('supports an explicit grace period for deterministic checks', () {
    final releasedAt = DateTime(2026, 8, 19);

    final updateAt = calculateMDeskAutomaticUpdateAt(
      releasedAt,
      graceDays: 0,
    );

    expect(updateAt, DateTime(2026, 8, 20));
  });

  test('is due at the deadline or on the next app start', () {
    final deadline = DateTime(2026, 8, 30);

    expect(
      isMDeskAutomaticUpdateDue(
        deadline,
        now: DateTime(2026, 8, 29, 23, 59, 59),
      ),
      isFalse,
    );
    expect(
      isMDeskAutomaticUpdateDue(deadline, now: deadline),
      isTrue,
    );
    expect(
      isMDeskAutomaticUpdateDue(
        deadline,
        now: DateTime(2026, 8, 31, 9),
      ),
      isTrue,
    );
  });
}
