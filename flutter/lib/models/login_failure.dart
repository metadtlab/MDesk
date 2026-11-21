import '../common/hbbs/hbbs.dart';

const loginLockoutNotice =
    '로그인 5회 실패 시 10분간 잠기며, 누적 10회 실패 시 계정이 잠겨 관리자 해제가 필요합니다.';

class LoginFailure extends RequestException {
  final String errorCode;
  final int failedAttempts;
  final int retryAfterSeconds;

  LoginFailure(int statusCode, String message,
      {this.errorCode = '',
      this.failedAttempts = 0,
      this.retryAfterSeconds = 0})
      : super(statusCode, message);

  factory LoginFailure.fromBody(int statusCode, Map<String, dynamic> body) {
    int number(String key) => int.tryParse('${body[key] ?? 0}') ?? 0;
    return LoginFailure(statusCode, '${body['error'] ?? ''}',
        errorCode: '${body['error_code'] ?? ''}',
        failedAttempts: number('failed_attempts'),
        retryAfterSeconds: number('retry_after_seconds'));
  }

  bool get showLockoutNotice =>
      errorCode == 'invalid_credentials' ||
      errorCode == 'login_temporarily_locked' ||
      errorCode == 'account_locked';
}
