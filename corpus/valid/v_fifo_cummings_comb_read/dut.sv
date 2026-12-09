module v_fifo_cummings_comb_read (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       wrst_n,
    input  logic       rrst_n,
    input  logic       winc,
    input  logic [7:0] wdata,
    input  logic [3:0] walt_in,
    input  logic       rinc,
    input  logic       local_en,
    output logic       wfull,
    output logic       rempty,
    output logic [7:0] rdata_q,
    output logic [3:0] qos_oh,
    output logic       dbg_q
);
    localparam int AW = 3;
    logic [7:0] mem [0:(1<<AW)-1];

    logic [AW:0] wbin, wgray, walt_q;
    logic [AW:0] wbin_n, wgray_n;
    logic [AW:0] rptr_sync1, rptr_sync2;

    wire wfull_n = (wgray_n == {~rptr_sync2[AW:AW-1], rptr_sync2[AW-2:0]}); //@mut site=fifo_full id=full rhs=(wgray_n == {~rptr_sync2[AW], rptr_sync2[AW-1:0]})
    assign wbin_n  = wbin + {3'd0, (winc & ~wfull)};
    assign wgray_n = wbin_n ^ (wbin_n >> 1); //@mut site=gray_enc id=wptr dst=wgray_n bin=wbin_n

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin   <= '0;
            wgray  <= '0;
            wfull  <= 1'b0;
            walt_q <= '0;
        end else begin
            wbin   <= wbin_n;
            wgray  <= wgray_n;
            wfull  <= wfull_n;
            walt_q <= walt_in;
        end
    end

    always_ff @(posedge wclk) begin
        if (winc && !wfull) mem[wbin[AW-1:0]] <= wdata;
    end

    // rptr -> wclk sync
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) rptr_sync1 <= '0;
        else         rptr_sync1 <= rgray;
    end
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) rptr_sync2 <= '0;
        else         rptr_sync2 <= rptr_sync1; //@mut site=sync_s2 id=rptr dst=rptr_sync2 s1=rptr_sync1 src=rgray
    end

    // Read side
    logic [AW:0] rbin, rgray;
    logic [AW:0] rbin_n, rgray_n;
    logic [AW:0] wptr_sync1, wptr_sync2;

    wire rempty_n = (rgray_n == wptr_sync2);
    assign rbin_n  = rbin + {3'd0, (rinc & ~rempty)};
    assign rgray_n = rbin_n ^ (rbin_n >> 1); //@mut site=gray_enc id=rptr dst=rgray_n bin=rbin_n

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin   <= '0;
            rgray  <= '0;
            rempty <= 1'b1;
        end else begin
            rbin   <= rbin_n;
            rgray  <= rgray_n;
            rempty <= rempty_n;
        end
    end

    // wptr -> rclk sync
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) wptr_sync1 <= '0;
        else         wptr_sync1 <= wgray; //@mut site=sync_s1 id=wptr dst=wptr_sync1 src=wgray alt=walt_q sel=walt_q[0]
    end
    always_ff @(posedge rclk or negedge rrst_n) begin //@mut site=s2_edge id=wptr clk=rclk
        if (!rrst_n) wptr_sync2 <= '0;
        else         wptr_sync2 <= wptr_sync1; //@mut site=sync_s2 id=wptr dst=wptr_sync2 s1=wptr_sync1 src=wgray
    end

    wire [7:0] rdata_comb = mem[rbin[AW-1:0]];
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rdata_q <= 8'd0;
            qos_oh  <= 4'd0;
            dbg_q   <= 1'b0;
        end else begin
            dbg_q <= local_en; //@mut site=s1_fanout id=wptr dst=dbg_q s1=wptr_sync1[0] local=local_en
            if (rinc && !rempty) begin //@mut site=qual_bypass id=rdata dst=rdata_q src=rdata_comb
                rdata_q <= rdata_comb;
                qos_oh  <= 4'b0001 << rdata_comb[1:0];
            end
        end
    end
endmodule
