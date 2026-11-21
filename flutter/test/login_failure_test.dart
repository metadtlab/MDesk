import 'package:flutter_hbb/models/login_failure.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test(
      'first credential failure retains policy notice and server attempt count',
      () {
    final failure = LoginFailure.fromBody(0, {
      'error': '계정 또는 비밀번호가 틀렸습니다! (누적 1회 실패)',
      'error_code': 'invalid_credentials',
      'failed_attempts': 1,
    });
    expect(failure.showLockoutNotice, isTrue);
    expect(failure.failedAttempts, 1);
    expect(loginLockoutNotice, contains('5회 실패 시 10분'));
    expect(loginLockoutNotice, contains('10회 실패 시 계정'));
  });

  test('temporary and admin locks preserve the authoritative server message',
      () {
    for (final code in ['login_temporarily_locked', 'account_locked']) {
      final failure = LoginFailure.fromBody(200, {
        'error':
            code == 'account_locked' ? '관리자에게 잠금 해제를 요청해 주세요.' : '10분간 잠겼습니다.',
        'error_code': code,
        'failed_attempts': code == 'account_locked' ? 10 : 5,
        'retry_after_seconds': code == 'account_locked' ? 0 : 600,
      });
      expect(failure.showLockoutNotice, isTrue);
      expect(failure.cause,
          code == 'account_locked' ? contains('관리자') : contains('10분'));
      expect(failure.retryAfterSeconds, code == 'account_locked' ? 0 : 600);
    }
  });

  test('network and other API failures do not claim a wrong password attempt',
      () {
    final failure = LoginFailure.fromBody(503, {'error': '서비스 점검 중'});
    expect(failure.showLockoutNotice, isFalse);
    expect(failure.failedAttempts, 0);
  });
}
