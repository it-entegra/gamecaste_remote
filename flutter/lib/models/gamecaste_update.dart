import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';

/// GameCaste admin edition: the version a downloaded and verified update is
/// ready for, or empty. Rust finds it, see src/gamecaste/admin_update.rs.
final gamecasteUpdateVersion = ''.obs;

void gamecasteCheckUpdate() {
  if (!isWindows || !bind.isOutgoingOnly()) return;
  platformFFI.registerEventHandler(
      'gamecaste_update_ready', 'gamecaste_update_ready', (evt) async {
    if (evt['version'] is String) {
      gamecasteUpdateVersion.value = evt['version'];
    }
  });
  gamecasteUpdateVersion.value = bind.mainGamecasteUpdateVersion();
}

void gamecasteInstallUpdate() {
  final error = bind.mainGamecasteInstallUpdate();
  if (error.isNotEmpty) {
    showToast(error);
  }
}
