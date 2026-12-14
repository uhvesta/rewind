package dev.rewind.rt;

import java.security.SecureRandom;
import java.util.UUID;

/**
 * Deterministic runtime hooks for {@link UUID#randomUUID()} and {@link SecureRandom}.
 *
 * <p>Active whenever a Rewind session is running so UUIDs and SecureRandom outputs are
 * reproducible across runs and replays from {@link RewindScheduler}'s independent
 * {@code entropyRng} stream. When no session is active, delegates to the real JDK APIs.
 */
public final class RewindRandomHooks {
    private RewindRandomHooks() {
    }

    private static RewindScheduler activeScheduler() {
        return RewindScheduler.isActive() ? RewindScheduler.current() : null;
    }

    private static void recordEntropyManifest(RewindScheduler sched, long count) {
        if (RewindScheduler.MANIFEST_ACTIVE) {
            sched.recordEntropyReadForManifest(count);
        }
    }

    public static UUID randomUUID() {
        RewindHooks.noteClinitEnvDependency("UUID.randomUUID");
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            long msb = (sched.nextEntropyLong() & 0xFFFFFFFFFFFF0FFFL) | 0x0000000000004000L;
            long lsb = (sched.nextEntropyLong() & 0x3FFFFFFFFFFFFFFFL) | 0x8000000000000000L;
            return new UUID(msb, lsb);
        }
        return UUID.randomUUID();
    }

    public static void secureRandomNextBytes(SecureRandom sr, byte[] bytes) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null || bytes == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, bytes.length > 0 ? bytes.length : 1L);
            sched.nextEntropyBytes(bytes);
            return;
        }
        sr.nextBytes(bytes);
    }

    public static byte[] secureRandomGenerateSeed(SecureRandom sr, int numBytes) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        if (numBytes < 0) {
            return sr.generateSeed(numBytes);
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, numBytes > 0 ? numBytes : 1L);
            byte[] out = new byte[numBytes];
            sched.nextEntropyBytes(out);
            return out;
        }
        return sr.generateSeed(numBytes);
    }

    public static byte[] secureRandomGetSeed(int numBytes) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (numBytes < 0) {
            return SecureRandom.getSeed(numBytes);
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, numBytes > 0 ? numBytes : 1L);
            byte[] out = new byte[numBytes];
            sched.nextEntropyBytes(out);
            return out;
        }
        return SecureRandom.getSeed(numBytes);
    }

    public static int secureRandomNextInt(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            return sched.nextEntropyInt();
        }
        return sr.nextInt();
    }

    public static int secureRandomNextIntBound(SecureRandom sr, int bound) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            return sched.nextEntropyIntBound(bound);
        }
        return sr.nextInt(bound);
    }

    public static int secureRandomNextInt(SecureRandom sr, int bound) {
        return secureRandomNextIntBound(sr, bound);
    }

    public static long secureRandomNextLong(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            return sched.nextEntropyLong();
        }
        return sr.nextLong();
    }

    public static double secureRandomNextDouble(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            long bits = sched.nextEntropyLong() >>> 11;
            return bits * 0x1.0p-53d;
        }
        return sr.nextDouble();
    }

    public static boolean secureRandomNextBoolean(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            return (sched.nextEntropyLong() & 1L) != 0L;
        }
        return sr.nextBoolean();
    }

    public static float secureRandomNextFloat(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            int bits = (int) (sched.nextEntropyLong() >>> 40);
            return bits * 0x1.0p-24f;
        }
        return sr.nextFloat();
    }

    public static double secureRandomNextGaussian(SecureRandom sr) {
        RewindHooks.noteClinitEnvDependency("SecureRandom");
        if (sr == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = activeScheduler();
        if (sched != null) {
            recordEntropyManifest(sched, 1L);
            double v1;
            double v2;
            double s;
            do {
                v1 = 2.0 * ((sched.nextEntropyLong() >>> 11) * 0x1.0p-53d) - 1.0;
                v2 = 2.0 * ((sched.nextEntropyLong() >>> 11) * 0x1.0p-53d) - 1.0;
                s = v1 * v1 + v2 * v2;
            } while (s >= 1.0 || s == 0.0);
            double multiplier = StrictMath.sqrt(-2.0 * StrictMath.log(s) / s);
            return v1 * multiplier;
        }
        return sr.nextGaussian();
    }
}
