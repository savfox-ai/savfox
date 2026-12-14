const platforms = require("../platforms.json");

module.exports = function resolvePlatform(os = process.platform, cpu = process.arch) {
  const entry = platforms.find((entry) => entry.os === os && entry.cpu === cpu);
  if (!entry) {
    throw new Error(`Unsupported platform: ${os} (${cpu})`);
  }
  return entry;
};
