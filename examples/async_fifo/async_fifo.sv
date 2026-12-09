module async_fifo #(
    parameter int DW = 8,
    parameter int AW = 3
) (
    input  logic          wclk,
    input  logic          wrst_n,
    input  logic          winc,
    input  logic [DW-1:0] wdata,
    output logic          wfull,

    input  logic          rclk,
    input  logic          rrst_n,
    input  logic          rinc,
    output logic [DW-1:0] rdata,
    output logic          rempty
);
    logic [DW-1:0] mem [0:(1<<AW)-1];

    logic [AW:0] wbin, wgray;
    logic [AW:0] wbin_n, wgray_n;
    logic [AW:0] rptr_sync1, rptr_sync2;

    logic [AW:0] rbin, rgray;
    logic [AW:0] rbin_n, rgray_n;
    logic [AW:0] wptr_sync1, wptr_sync2;

    assign wbin_n  = wbin + {{AW{1'b0}}, (winc & ~wfull)};
    assign wgray_n = wbin_n ^ (wbin_n >> 1);
    wire   wfull_n = (wgray_n == {~rptr_sync2[AW:AW-1], rptr_sync2[AW-2:0]});

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin       <= '0;
            wgray      <= '0;
            wfull      <= 1'b0;
            rptr_sync1 <= '0;
            rptr_sync2 <= '0;
        end else begin
            wbin       <= wbin_n;
            wgray      <= wgray_n;
            wfull      <= wfull_n;
            rptr_sync1 <= rgray;
            rptr_sync2 <= rptr_sync1;
        end
    end

    always_ff @(posedge wclk) begin
        if (winc && !wfull) begin
            mem[wbin[AW-1:0]] <= wdata;
        end
    end

    assign rbin_n   = rbin + {{AW{1'b0}}, (rinc & ~rempty)};
    assign rgray_n  = rbin_n ^ (rbin_n >> 1);
    wire   rempty_n = (rgray_n == wptr_sync2);

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin       <= '0;
            rgray      <= '0;
            rempty     <= 1'b1;
            wptr_sync1 <= '0;
            wptr_sync2 <= '0;
            rdata      <= '0;
        end else begin
            rbin       <= rbin_n;
            rgray      <= rgray_n;
            rempty     <= rempty_n;
            wptr_sync1 <= wgray;
            wptr_sync2 <= wptr_sync1;
            if (rinc && !rempty) begin
                rdata <= mem[rbin[AW-1:0]];
            end
        end
    end
endmodule
