import java.util.ArrayDeque;
import java.util.Random;

/** Allocates garbage with a bounded live set. Usage: Churn millis liveArrays humongousEvery (0 = never). */
public class Churn {
    static Object sink;

    public static void main(String[] args) {
        long end = System.currentTimeMillis() + Long.parseLong(args[0]);
        int liveArrays = Integer.parseInt(args[1]);
        int humongousEvery = Integer.parseInt(args[2]);
        ArrayDeque<byte[]> live = new ArrayDeque<>();
        Random random = new Random(1);
        for (long n = 0; System.currentTimeMillis() < end; n++) {
            byte[] array = new byte[1024 + random.nextInt(8192)];
            sink = array;
            if (n % 8 == 0) {
                live.add(array);
                if (live.size() > liveArrays) {
                    live.poll();
                }
            }
            if (humongousEvery > 0 && n % humongousEvery == 0) {
                sink = new byte[3 << 20];
            }
        }
        System.gc();
    }
}
