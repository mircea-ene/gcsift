import com.microsoft.gctoolkit.GCToolKit;
import com.microsoft.gctoolkit.aggregator.Aggregates;
import com.microsoft.gctoolkit.aggregator.Aggregation;
import com.microsoft.gctoolkit.aggregator.Aggregator;
import com.microsoft.gctoolkit.aggregator.Collates;
import com.microsoft.gctoolkit.aggregator.EventSource;
import com.microsoft.gctoolkit.event.g1gc.G1GCPauseEvent;
import com.microsoft.gctoolkit.io.SingleGCLogFile;
import java.nio.file.Path;
import java.util.logging.LogManager;

/**
 * Reads a G1 log with GCToolKit and prints the number of pauses, their total and the longest one.
 * bench.sh uses it, because GCToolKit is a library without a program of its own.
 */
public class GcToolKitPauses {
    @Aggregates({EventSource.G1GC})
    public static class PauseAggregator extends Aggregator<Pauses> {
        public PauseAggregator(Pauses pauses) {
            super(pauses);
            register(G1GCPauseEvent.class, event -> aggregation().add(event.getDuration()));
        }
    }

    @Collates(PauseAggregator.class)
    public static class Pauses extends Aggregation {
        private long count;
        private double totalSeconds;
        private double maxSeconds;

        void add(double seconds) {
            count++;
            totalSeconds += seconds;
            maxSeconds = Math.max(maxSeconds, seconds);
        }

        @Override
        public boolean hasWarning() {
            return false;
        }

        @Override
        public boolean isEmpty() {
            return count == 0;
        }
    }

    public static void main(String[] args) throws Exception {
        // It warns about every pause that it does not know, which would only cost it time.
        LogManager.getLogManager().reset();
        GCToolKit toolKit = new GCToolKit();
        toolKit.loadAggregation(new Pauses());
        Pauses pauses = toolKit.analyze(new SingleGCLogFile(Path.of(args[0])))
                .getAggregation(Pauses.class)
                .orElseThrow();
        System.out.printf("%d pauses, total %.3f ms, longest %.3f ms%n",
                pauses.count, pauses.totalSeconds * 1000, pauses.maxSeconds * 1000);
    }
}
