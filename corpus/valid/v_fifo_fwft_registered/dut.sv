module v_fifo_fwft_registered (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       wrst_n,
    input  logic       rrst_n,
    input  logic       winc,
    input  logic [7:0] wdata,
    input  logic [3:0] walt_in,
    input  logic       rpop,
    input  logic       local_en,
    output logic       wfull,
    output logic       rvalid,
    output logic [7:0] rdata,
    output logic       wactive_out
);
    localparam int AW = 3;
    logic [7:0] mem [0:(1<<AW)-1];

    logic [AW:0] wbin, wgray, walt_q;
    logic [AW:0] rptr_sync1, rptr_sync2;
    wire [AW:0]  wbin_n  = wbin + {3'd0, (winc & ~wfull)};
    wire [AW:0]  wgray_n = wbin_n ^ (wbin_n >> 1); //@mut site=gray_enc id=wptr dst=wgray_n bin=wbin_n

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin   <= '0;
            wgray  <= '0;
            wfull  <= 1'b0;
            walt_q <= '0;
        end else begin
            wbin   <= wbin_n;
            wgray  <= wgray_n;
            wfull  <= (wgray_n == {~rptr_sync2[AW:AW-1], rptr_sync2[AW-2:0]});
            walt_q <= walt_in;
        end
    end

    always_ff @(posedge wclk) begin
        if (winc && !wfull) mem[wbin[AW-1:0]] <= wdata;
    end

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin rptr_sync1 <= '0; rptr_sync2 <= '0; end
        else         begin rptr_sync1 <= rgray; rptr_sync2 <= rptr_sync1; end
    end

    // Read side + FWFT prefetch register
    logic [AW:0] rbin, rgray;
    logic [AW:0] wptr_sync1, wptr_sync2;
    logic        wflag_a, wflag_sync1, wflag_sync2;

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) wflag_a <= 1'b0;
        else         wflag_a <= winc;
    end
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) wflag_sync1 <= 1'b0;
        else         wflag_sync1 <= wflag_a;
    end
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) wflag_sync2 <= 1'b0;
        else         wflag_sync2 <= wflag_sync1; //@mut site=sync_s2 id=wflag dst=wflag_sync2 s1=wflag_sync1 src=wflag_a mask=local_en en=walt_q[0]
    end
    assign wactive_out = wflag_sync2;

    wire core_empty = (rgray == wptr_sync2);
    wire prefetch   = (!core_empty) && (!rvalid || rpop);
    wire [AW:0] rbin_n  = rbin + {3'd0, prefetch};
    wire [AW:0] rgray_n = rbin_n ^ (rbin_n >> 1); //@mut site=gray_enc id=rptr dst=rgray_n bin=rbin_n

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) wptr_sync1 <= '0;
        else         wptr_sync1 <= wgray; //@mut site=sync_s1 id=wptr dst=wptr_sync1 src=wgray alt=walt_q sel=walt_q[0]
    end
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) wptr_sync2 <= '0;
        else         wptr_sync2 <= wptr_sync1; //@mut site=sync_s2 id=wptr dst=wptr_sync2 s1=wptr_sync1 src=wgray
    end

    wire [7:0] mem_rd = mem[rbin[AW-1:0]];
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin   <= '0;
            rgray  <= '0;
            rvalid <= 1'b0;
            rdata  <= 8'd0;
        end else begin
            rbin  <= rbin_n;
            rgray <= rgray_n;
            if (prefetch) begin //@mut site=qual_bypass id=rdata dst=rdata src=mem_rd
                rdata  <= mem_rd;
                rvalid <= 1'b1;
            end else if (rpop) begin
                rvalid <= 1'b0;
            end
        end
    end
endmodule
