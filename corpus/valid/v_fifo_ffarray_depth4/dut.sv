module v_fifo_ffarray_depth4 (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       rst_n,
    input  logic       winc,
    input  logic [8:0] wdata,
    input  logic       rinc,
    output logic       wfull,
    output logic       rempty,
    output logic [7:0] rdata_q,
    output logic       eop_q
);
    logic [8:0] slot0, slot1, slot2, slot3;
    logic [2:0] wbin, wgray, rptr_s1, rptr_s2;
    logic [2:0] rbin, rgray, wptr_s1, wptr_s2;

    wire [2:0] wbin_n  = wbin + {2'd0, (winc & ~wfull)};
    wire [2:0] wgray_n = wbin_n ^ (wbin_n >> 1);
    wire [2:0] rbin_n  = rbin + {2'd0, (rinc & ~rempty)};
    wire [2:0] rgray_n = rbin_n ^ (rbin_n >> 1);

    always_ff @(posedge wclk or negedge rst_n) begin
        if (!rst_n) begin
            wbin <= 3'd0; wgray <= 3'd0; wfull <= 1'b0;
            slot0 <= '0; slot1 <= '0; slot2 <= '0; slot3 <= '0;
            rptr_s1 <= 3'd0; rptr_s2 <= 3'd0;
        end else begin
            wbin    <= wbin_n;
            wgray   <= wgray_n;
            wfull   <= (wgray_n == {~rptr_s2[2:1], rptr_s2[0]});
            rptr_s1 <= rgray;
            rptr_s2 <= rptr_s1;
            if (winc && !wfull) begin
                case (wbin[1:0])
                    2'd0: slot0 <= wdata;
                    2'd1: slot1 <= wdata;
                    2'd2: slot2 <= wdata;
                    default: slot3 <= wdata;
                endcase
            end
        end
    end

    logic [8:0] rd_mux;
    always_comb begin
        case (rbin[1:0])
            2'd0: rd_mux = slot0;
            2'd1: rd_mux = slot1;
            2'd2: rd_mux = slot2;
            default: rd_mux = slot3;
        endcase
    end

    always_ff @(posedge rclk or negedge rst_n) begin
        if (!rst_n) begin
            rbin <= 3'd0; rgray <= 3'd0; rempty <= 1'b1;
            wptr_s1 <= 3'd0; wptr_s2 <= 3'd0;
            rdata_q <= 8'd0; eop_q <= 1'b0;
        end else begin
            rbin    <= rbin_n;
            rgray   <= rgray_n;
            rempty  <= (rgray_n == wptr_s2);
            wptr_s1 <= wgray;
            wptr_s2 <= wptr_s1;
            if (rinc && !rempty) begin
                rdata_q <= rd_mux[7:0];
                eop_q   <= rd_mux[8];
            end
        end
    end
endmodule
