module v_fifo_mem_depth16 (
    input  logic        wclk,
    input  logic        rclk,
    input  logic        wrst_n,
    input  logic        rrst_n,
    input  logic        winc,
    input  logic [15:0] wdata,
    input  logic        rinc,
    output logic        wfull,
    output logic        rempty,
    output logic [15:0] rdata_q
);
    localparam int AW = 4;
    logic [15:0] mem [0:15];

    logic [AW:0] wbin, wgray, rptr_sync1, rptr_sync2;
    logic [AW:0] rbin, rgray, wptr_sync1, wptr_sync2;

    wire [AW:0] wbin_n  = wbin + {4'd0, (winc & ~wfull)};
    wire [AW:0] wgray_n = wbin_n ^ (wbin_n >> 1); //@mut site=gray_enc id=wptr dst=wgray_n bin=wbin_n
    wire [AW:0] rbin_n  = rbin + {4'd0, (rinc & ~rempty)};
    wire [AW:0] rgray_n = rbin_n ^ (rbin_n >> 1); //@mut site=gray_enc id=rptr dst=rgray_n bin=rbin_n

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin <= '0; wgray <= '0; wfull <= 1'b0;
            rptr_sync1 <= '0; rptr_sync2 <= '0;
        end else begin
            wbin       <= wbin_n;
            wgray      <= wgray_n;
            wfull      <= (wgray_n == {~rptr_sync2[AW:AW-1], rptr_sync2[AW-2:0]});
            rptr_sync1 <= rgray;
            rptr_sync2 <= rptr_sync1;
        end
    end

    always_ff @(posedge wclk) begin
        if (winc && !wfull) mem[wbin[AW-1:0]] <= wdata;
    end

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin <= '0; rgray <= '0; rempty <= 1'b1;
            wptr_sync1 <= '0; wptr_sync2 <= '0;
            rdata_q <= 16'd0;
        end else begin
            rbin       <= rbin_n;
            rgray      <= rgray_n;
            rempty     <= (rgray_n == wptr_sync2);
            wptr_sync1 <= wgray;
            wptr_sync2 <= wptr_sync1; //@mut site=sync_s2 id=wptr dst=wptr_sync2 s1=wptr_sync1 src=wgray
            if (rinc && !rempty) rdata_q <= mem[rbin[AW-1:0]];
        end
    end
endmodule
