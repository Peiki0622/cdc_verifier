module v_fifo_param_width #(
    parameter int DW = 8,
    parameter int AW = 2
) (
    input  logic          wclk,
    input  logic          rclk,
    input  logic          rst_n,
    input  logic          winc,
    input  logic [DW-1:0] wdata,
    input  logic          rinc,
    output logic          wfull,
    output logic          rempty,
    output logic [DW-1:0] rdata_q
);
    logic [DW-1:0] mem [0:(1<<AW)-1];
    logic [AW:0] wbin, wgray, rptr_s1, rptr_s2;
    logic [AW:0] rbin, rgray, wptr_s1, wptr_s2;

    wire [AW:0] wbin_n  = wbin + {{AW{1'b0}}, (winc & ~wfull)};
    wire [AW:0] wgray_n = wbin_n ^ (wbin_n >> 1);
    wire [AW:0] rbin_n  = rbin + {{AW{1'b0}}, (rinc & ~rempty)};
    wire [AW:0] rgray_n = rbin_n ^ (rbin_n >> 1);

    always_ff @(posedge wclk or negedge rst_n) begin
        if (!rst_n) begin
            wbin <= '0; wgray <= '0; wfull <= 1'b0;
            rptr_s1 <= '0; rptr_s2 <= '0;
        end else begin
            wbin    <= wbin_n;
            wgray   <= wgray_n;
            wfull   <= (wgray_n == {~rptr_s2[AW:AW-1], rptr_s2[AW-2:0]});
            rptr_s1 <= rgray;
            rptr_s2 <= rptr_s1;
        end
    end
    always_ff @(posedge wclk) begin
        if (winc && !wfull) mem[wbin[AW-1:0]] <= wdata;
    end

    always_ff @(posedge rclk or negedge rst_n) begin
        if (!rst_n) begin
            rbin <= '0; rgray <= '0; rempty <= 1'b1;
            wptr_s1 <= '0; wptr_s2 <= '0; rdata_q <= '0;
        end else begin
            rbin    <= rbin_n;
            rgray   <= rgray_n;
            rempty  <= (rgray_n == wptr_s2);
            wptr_s1 <= wgray;
            wptr_s2 <= wptr_s1;
            if (rinc && !rempty) rdata_q <= mem[rbin[AW-1:0]];
        end
    end
endmodule
